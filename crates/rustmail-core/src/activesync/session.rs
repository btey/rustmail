//! One account's conversation with its server: the HTTP client, the saved
//! state (device identity, policy key, synchronization keys) and the steps
//! every sync cycle starts with: negotiate, provision, `FolderSync`.
//!
//! Later steps (mail, calendar and contacts `Sync`, sending, `Ping`) add
//! methods to [`Session`] and go through [`Session::run`], which provisions
//! again once when the server asks for it (HTTP 449 or a provisioning status).

use super::client::{ClientParams, EasClient, Reply, ServerInfo};
use super::store::{self, FolderRow, State};
use super::wbxml::Node;
use crate::db::Db;
use crate::error::{CoreError, Result};

/// Most folders one account may have; a server that sends more is refused.
const MAX_FOLDERS: usize = 20_000;

/// What connecting found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connected {
    pub version: String,
    pub server_version: String,
    /// What the server's policy asks, in plain words (empty without one).
    pub policy_statements: Vec<String>,
    /// Whether this connection had to provision the device.
    pub provisioned: bool,
    pub commands: Vec<String>,
}

/// The outcome of one `FolderSync`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderSummary {
    pub total: usize,
    pub added: usize,
    pub updated: usize,
    pub deleted: usize,
}

pub struct Session {
    pub client: EasClient,
    pub account_id: i64,
    db: Db,
    pub state: State,
    info: ServerInfo,
}

/// A provisioning status inside a command answer: `141` the device is not
/// provisioned, `142` the policy needs refreshing, `143` the policy key is
/// invalid.
fn needs_provisioning(status: &str) -> bool {
    matches!(status, "141" | "142" | "143")
}

impl Session {
    /// Open the session of `account_id`: the saved device identity and policy
    /// key are used, a new identity is created on first use.
    pub async fn open(db: Db, account_id: i64, mut params: ClientParams) -> Result<Self> {
        let state = db
            .write(move |conn| store::ensure_state(conn, account_id))
            .await?;
        params.device_id.clone_from(&state.device_id);
        let mut client = EasClient::new(params)?;
        client.set_policy_key(&state.policy_key);
        if !state.protocol_version.is_empty() {
            client.set_version(&state.protocol_version);
        }
        Ok(Self {
            client,
            account_id,
            db,
            state,
            info: ServerInfo::default(),
        })
    }

    pub fn server_info(&self) -> &ServerInfo {
        &self.info
    }

    async fn save_policy(&mut self) -> Result<()> {
        let account_id = self.account_id;
        let key = self.client.policy_key().to_owned();
        let version = self.client.version().to_owned();
        self.state.policy_key.clone_from(&key);
        self.state.protocol_version.clone_from(&version);
        self.db
            .write(move |conn| store::save_policy(conn, account_id, &key, &version))
            .await
    }

    /// Provision the device and keep what the server granted.
    async fn provision(&mut self) -> Result<super::policy::Provisioned> {
        let provisioned = self.client.provision().await?;
        self.save_policy().await?;
        Ok(provisioned)
    }

    /// Negotiate the protocol version and, when the device is not
    /// provisioned yet, provision it.
    pub async fn connect(&mut self) -> Result<Connected> {
        let info = self.client.negotiate().await?;
        let mut statements = Vec::new();
        let mut provisioned = false;
        if self.client.policy_key() == "0" && info.supports("Provision") {
            let result = self.provision().await?;
            statements = result.statements;
            provisioned = result.policy_key != "0";
        }
        self.save_policy().await?;
        let connected = Connected {
            version: self.client.version().to_owned(),
            server_version: info.server_version.clone(),
            policy_statements: statements,
            provisioned,
            commands: info.commands.clone(),
        };
        self.info = info;
        Ok(connected)
    }

    /// Send a command; when the server wants provisioning (HTTP 449), provision
    /// and send it once more. An empty answer is `Ok(None)`.
    pub async fn run(&mut self, command: &str, request: Option<&Node>) -> Result<Option<Node>> {
        self.run_with(command, request, &super::client::CommandOptions::default())
            .await
    }

    /// [`Session::run`] with its own timeout, size limit or send handling.
    pub async fn run_with(
        &mut self,
        command: &str,
        request: Option<&Node>,
        options: &super::client::CommandOptions,
    ) -> Result<Option<Node>> {
        for attempt in 0..2 {
            match self.client.command_with(command, request, options).await? {
                Reply::Ok(node) => return Ok(node),
                Reply::NeedsProvision if attempt == 0 => {
                    self.provision().await?;
                }
                Reply::NeedsProvision => break,
            }
        }
        Err(CoreError::Network(
            "The server keeps asking for provisioning.".into(),
        ))
    }

    /// Read the folder hierarchy (`FolderSync`) and store what changed.
    pub async fn folder_sync(&mut self) -> Result<FolderSummary> {
        let mut resets = 0;
        loop {
            let request = Node::el("FolderHierarchy", "FolderSync").with(Node::text(
                "FolderHierarchy",
                "SyncKey",
                &self.state.folder_sync_key,
            ));
            let answer = self
                .run("FolderSync", Some(&request))
                .await?
                .ok_or_else(|| {
                    CoreError::Network("The server sent an empty FolderSync answer.".into())
                })?;
            if !answer.is("FolderHierarchy", "FolderSync") {
                return Err(CoreError::Network(
                    "The FolderSync answer is not a FolderSync document.".into(),
                ));
            }
            let status = answer.child_text("FolderHierarchy", "Status").unwrap_or("");
            match status {
                "1" => return self.apply_folder_sync(&answer).await,
                // The key is unknown to the server: start over.
                "9" if resets == 0 => {
                    resets += 1;
                    let account_id = self.account_id;
                    self.db
                        .write(move |conn| store::forget_folders(conn, account_id))
                        .await?;
                    self.state.folder_sync_key = "0".into();
                }
                status if needs_provisioning(status) && resets == 0 => {
                    resets += 1;
                    self.provision().await?;
                }
                other => {
                    return Err(CoreError::Network(format!(
                        "The server could not list the folders (FolderSync status {}).",
                        if other.is_empty() { "?" } else { other }
                    )));
                }
            }
        }
    }

    async fn apply_folder_sync(&mut self, answer: &Node) -> Result<FolderSummary> {
        let new_key = answer
            .child_text("FolderHierarchy", "SyncKey")
            .filter(|key| !key.is_empty())
            .ok_or_else(|| CoreError::Network("The FolderSync answer has no sync key.".into()))?
            .to_owned();
        let mut changed = Vec::new();
        let mut deleted = Vec::new();
        let (mut added, mut updated) = (0, 0);
        if let Some(changes) = answer.child("FolderHierarchy", "Changes") {
            for change in &changes.children {
                if change.is("FolderHierarchy", "Add") || change.is("FolderHierarchy", "Update") {
                    if change.is("FolderHierarchy", "Add") {
                        added += 1;
                    } else {
                        updated += 1;
                    }
                    if let Some(folder) = folder_from(change) {
                        changed.push(folder);
                    }
                } else if change.is("FolderHierarchy", "Delete")
                    && let Some(id) = change
                        .child_text("FolderHierarchy", "ServerId")
                        .filter(|id| !id.is_empty())
                {
                    deleted.push(id.to_owned());
                }
            }
        }
        if changed.len() + deleted.len() > MAX_FOLDERS {
            return Err(CoreError::Network(
                "The server listed too many folders.".into(),
            ));
        }
        let account_id = self.account_id;
        let key = new_key.clone();
        let removed = deleted.len();
        let total = self
            .db
            .write(move |conn| {
                store::apply_folder_sync(conn, account_id, &key, &changed, &deleted)?;
                Ok(store::folders(conn, account_id)?.len())
            })
            .await?;
        if total > MAX_FOLDERS {
            return Err(CoreError::Network(
                "The server listed too many folders.".into(),
            ));
        }
        self.state.folder_sync_key = new_key;
        Ok(FolderSummary {
            total,
            added,
            updated,
            deleted: removed,
        })
    }

    /// The stored folder hierarchy.
    pub async fn folders(&self) -> Result<Vec<FolderRow>> {
        let account_id = self.account_id;
        self.db
            .read(move |conn| store::folders(conn, account_id))
            .await
    }
}

fn folder_from(change: &Node) -> Option<FolderRow> {
    let text = |name: &str| change.child_text("FolderHierarchy", name).map(str::trim);
    let server_id = text("ServerId").filter(|id| !id.is_empty() && id.len() <= 256)?;
    let display_name: String = text("DisplayName")
        .unwrap_or("")
        .chars()
        .take(1024)
        .collect();
    Some(FolderRow {
        server_id: server_id.to_owned(),
        parent_id: text("ParentId").unwrap_or("0").chars().take(256).collect(),
        display_name,
        folder_type: text("Type")
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(1),
        sync_key: "0".into(),
    })
}

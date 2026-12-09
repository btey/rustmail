//! Provisioning (MS-ASPROV): what the server asks of a device, what Rustmail
//! can honour and what it cannot.
//!
//! A server may require a device password, device encryption, a screen lock
//! and similar rules. A desktop mail client cannot enforce those, so Rustmail
//! tells the user what the server asks for and refuses to connect rather than
//! pretend to comply (it never sends the "policy applied" acknowledgement for
//! a policy it did not apply). A **remote wipe** request is never obeyed and
//! never acknowledged: it is reported as an error.

use super::client::{EasClient, Reply};
use super::wbxml::Node;
use crate::error::{CoreError, Result};

const POLICY_TYPE: &str = "MS-EAS-Provisioning-WBXML";

/// The rules of one `EASProvisionDoc`, reduced to what matters here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub password_required: bool,
    pub alphanumeric_password: bool,
    pub min_password_length: Option<u32>,
    pub max_inactivity_lock_secs: Option<u32>,
    pub max_failed_attempts: Option<u32>,
    pub require_device_encryption: bool,
    pub require_storage_card_encryption: bool,
    pub attachments_enabled: bool,
    pub max_attachment_size: Option<u64>,
    pub require_signed_smime: bool,
    pub require_encrypted_smime: bool,
    pub allow_html_email: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            password_required: false,
            alphanumeric_password: false,
            min_password_length: None,
            max_inactivity_lock_secs: None,
            max_failed_attempts: None,
            require_device_encryption: false,
            require_storage_card_encryption: false,
            attachments_enabled: true,
            max_attachment_size: None,
            require_signed_smime: false,
            require_encrypted_smime: false,
            allow_html_email: true,
        }
    }
}

impl Policy {
    /// Read an `EASProvisionDoc`. Missing values keep their defaults.
    pub fn from_doc(doc: &Node) -> Self {
        let text = |name: &str| doc.child_text("Provision", name).map(str::trim);
        let flag = |name: &str, default: bool| match text(name) {
            Some("1") => true,
            Some("0") => false,
            _ => default,
        };
        let number = |name: &str| text(name).and_then(|value| value.parse::<u64>().ok());
        Self {
            password_required: flag("DevicePasswordEnabled", false),
            alphanumeric_password: flag("AlphanumericDevicePasswordRequired", false),
            min_password_length: number("MinDevicePasswordLength")
                .and_then(|value| u32::try_from(value).ok()),
            max_inactivity_lock_secs: number("MaxInactivityTimeDeviceLock")
                .and_then(|value| u32::try_from(value).ok()),
            max_failed_attempts: number("MaxDevicePasswordFailedAttempts")
                .and_then(|value| u32::try_from(value).ok()),
            require_device_encryption: flag("RequireDeviceEncryption", false),
            require_storage_card_encryption: flag("RequireStorageCardEncryption", false),
            attachments_enabled: flag("AttachmentsEnabled", true),
            max_attachment_size: number("MaxAttachmentSize"),
            require_signed_smime: flag("RequireSignedSMIMEMessages", false),
            require_encrypted_smime: flag("RequireEncryptedSMIMEMessages", false),
            allow_html_email: flag("AllowHTMLEmail", true),
        }
    }

    /// The rules Rustmail cannot honour, in plain words. Empty means the
    /// policy can be accepted.
    pub fn unmet(&self) -> Vec<String> {
        let mut unmet = Vec::new();
        if self.password_required {
            let mut text = String::from("a device password or PIN");
            if let Some(length) = self.min_password_length.filter(|length| *length > 0) {
                text.push_str(&format!(" of at least {length} characters"));
            }
            if let Some(attempts) = self.max_failed_attempts.filter(|attempts| *attempts > 0) {
                text.push_str(&format!(
                    ", with the data wiped after {attempts} failed attempts"
                ));
            }
            unmet.push(text);
        }
        if self.require_device_encryption {
            unmet.push("an encrypted device".into());
        }
        if self.require_storage_card_encryption {
            unmet.push("an encrypted storage card".into());
        }
        if self.require_signed_smime {
            unmet.push("every message signed with S/MIME".into());
        }
        if self.require_encrypted_smime {
            unmet.push("every message encrypted with S/MIME".into());
        }
        unmet
    }

    /// What the server asks, as short plain statements (for the account's
    /// status and for support).
    pub fn statements(&self) -> Vec<String> {
        let mut lines = Vec::new();
        lines.push(if self.password_required {
            "Device password: required".to_owned()
        } else {
            "Device password: not required".to_owned()
        });
        if self.require_device_encryption || self.require_storage_card_encryption {
            lines.push("Device encryption: required".into());
        }
        if !self.attachments_enabled {
            lines.push("Attachments: switched off by the server".into());
        } else if let Some(size) = self.max_attachment_size.filter(|size| *size > 0) {
            lines.push(format!("Attachments: at most {size} bytes"));
        }
        if !self.allow_html_email {
            lines.push("HTML mail: not allowed".into());
        }
        lines
    }
}

/// What provisioning found out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Provisioned {
    /// The policy key to send with every later command (`"0"` when the server
    /// has no policy for this device).
    pub policy_key: String,
    /// What the server asked, in plain words (empty without a policy).
    pub statements: Vec<String>,
    pub policy: Policy,
}

fn wipe_requested(node: &Node) -> bool {
    node.is("Provision", "RemoteWipe") || node.children.iter().any(wipe_requested)
}

fn refused_wipe() -> CoreError {
    CoreError::Auth(
        "The server asked this device to erase its data (remote wipe). Rustmail never does \
         that and did not confirm it; the account was not connected."
            .into(),
    )
}

/// What the server learns about this device (MS-ASPROV: from version 14.1 a
/// server may refuse `Provision` with status 165, "device information
/// required", until the request carries it).
fn device_information() -> Node {
    let set = Node::el("Settings", "Set")
        .with(Node::text("Settings", "Model", "Rustmail"))
        .with(Node::text("Settings", "FriendlyName", "Rustmail"))
        .with(Node::text(
            "Settings",
            "OS",
            format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
        ))
        .with(Node::text("Settings", "OSLanguage", "en-us"))
        .with(Node::text("Settings", "UserAgent", "Rustmail"));
    Node::el("Settings", "DeviceInformation").with(set)
}

fn sends_device_information(version: &str) -> bool {
    version
        .parse::<f32>()
        .map(|number| number >= 14.1)
        .unwrap_or(false)
}

fn provision_request(key: Option<&str>, with_device: bool) -> Node {
    let mut policy =
        Node::el("Provision", "Policy").with(Node::text("Provision", "PolicyType", POLICY_TYPE));
    if let Some(key) = key {
        policy.push(Node::text("Provision", "PolicyKey", key));
        policy.push(Node::text("Provision", "Status", "1"));
    }
    let mut request = Node::el("Provision", "Provision");
    if with_device {
        request.push(device_information());
    }
    request.push(Node::el("Provision", "Policies").with(policy));
    request
}

async fn send(client: &EasClient, request: &Node) -> Result<Node> {
    match client.command("Provision", Some(request)).await? {
        Reply::Ok(Some(node)) => Ok(node),
        Reply::Ok(None) => Err(CoreError::Network(
            "The server sent an empty answer to the provisioning request.".into(),
        )),
        Reply::NeedsProvision => Err(CoreError::Network(
            "The server asked for provisioning while provisioning.".into(),
        )),
    }
}

fn status_of(node: &Node) -> Option<&str> {
    node.child_text("Provision", "Status")
}

impl EasClient {
    /// The two-step provisioning handshake. On success the client sends the
    /// granted policy key from then on.
    pub async fn provision(&mut self) -> Result<Provisioned> {
        self.set_policy_key("0");
        let with_device = sends_device_information(self.version());
        let first = send(self, &provision_request(None, with_device)).await?;
        if wipe_requested(&first) {
            return Err(refused_wipe());
        }
        if status_of(&first) != Some("1") {
            return Err(CoreError::Network(format!(
                "The server refused provisioning (status {}).",
                status_of(&first).unwrap_or("?")
            )));
        }
        let policy_node = first
            .child("Provision", "Policies")
            .and_then(|policies| policies.child("Provision", "Policy"))
            .ok_or_else(|| CoreError::Network("The provisioning answer has no policy.".into()))?;
        match policy_node.child_text("Provision", "Status") {
            // "There is no policy for this client": nothing to accept.
            Some("2") => {
                return Ok(Provisioned {
                    policy_key: "0".into(),
                    statements: Vec::new(),
                    policy: Policy::default(),
                });
            }
            Some("1") => {}
            other => {
                return Err(CoreError::Network(format!(
                    "The server could not give a policy (status {}).",
                    other.unwrap_or("?")
                )));
            }
        }
        let temporary_key = policy_node
            .child_text("Provision", "PolicyKey")
            .filter(|key| !key.is_empty())
            .ok_or_else(|| CoreError::Network("The policy has no key.".into()))?
            .to_owned();
        let policy = policy_node
            .child("Provision", "Data")
            .and_then(|data| data.child("Provision", "EASProvisionDoc"))
            .map(Policy::from_doc)
            .unwrap_or_default();
        let unmet = policy.unmet();
        if !unmet.is_empty() {
            return Err(CoreError::Auth(format!(
                "The server requires {}. Rustmail cannot provide that on a computer, so the \
                 account was not connected and nothing was acknowledged to the server.",
                unmet.join(" and ")
            )));
        }
        let statements = policy.statements();
        let second = send(self, &provision_request(Some(&temporary_key), false)).await?;
        if wipe_requested(&second) {
            return Err(refused_wipe());
        }
        let granted = second
            .child("Provision", "Policies")
            .and_then(|policies| policies.child("Provision", "Policy"))
            .filter(|policy| policy.child_text("Provision", "Status") == Some("1"))
            .and_then(|policy| policy.child_text("Provision", "PolicyKey"))
            .filter(|_| status_of(&second) == Some("1"))
            .ok_or_else(|| CoreError::Network("The server did not grant the policy key.".into()))?
            .to_owned();
        self.set_policy_key(&granted);
        Ok(Provisioned {
            policy_key: granted,
            statements,
            policy,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(values: &[(&str, &str)]) -> Node {
        let mut node = Node::el("Provision", "EASProvisionDoc");
        for (name, value) in values {
            node.push(Node::text("Provision", name, *value));
        }
        node
    }

    #[test]
    fn a_policy_with_nothing_special_can_be_accepted() {
        let policy = Policy::from_doc(&doc(&[
            ("DevicePasswordEnabled", "0"),
            ("AttachmentsEnabled", "1"),
            ("MaxAttachmentSize", "5242880"),
        ]));
        assert!(policy.unmet().is_empty());
        assert_eq!(
            policy.statements(),
            vec![
                "Device password: not required".to_owned(),
                "Attachments: at most 5242880 bytes".to_owned()
            ]
        );
        assert!(Policy::from_doc(&doc(&[])).unmet().is_empty());
    }

    #[test]
    fn passwords_encryption_and_smime_are_listed_as_unmet() {
        let policy = Policy::from_doc(&doc(&[
            ("DevicePasswordEnabled", "1"),
            ("MinDevicePasswordLength", "6"),
            ("MaxDevicePasswordFailedAttempts", "8"),
            ("RequireDeviceEncryption", "1"),
            ("RequireSignedSMIMEMessages", "1"),
        ]));
        let unmet = policy.unmet().join(" | ");
        assert!(unmet.contains("at least 6 characters"), "{unmet}");
        assert!(unmet.contains("wiped after 8 failed attempts"), "{unmet}");
        assert!(unmet.contains("encrypted device"), "{unmet}");
        assert!(unmet.contains("signed with S/MIME"), "{unmet}");
    }

    #[test]
    fn a_remote_wipe_element_is_found_anywhere_in_the_answer() {
        let answer = Node::el("Provision", "Provision")
            .with(Node::text("Provision", "Status", "1"))
            .with(Node::el("Provision", "RemoteWipe"));
        assert!(wipe_requested(&answer));
        assert!(!wipe_requested(&Node::el("Provision", "Provision")));
    }
}

//! Automatic replies (out of office) kept on the account's server. Adapted from
//! Flectar Mail's design: the app saves them to the server and reads them back,
//! so replies set in webmail show too; it never sends replies itself, so the
//! server keeps its own rules against replying to lists, automatic mail and
//! spam. Here that is the JMAP VacationResponse; other kinds of account say
//! so instead of pretending.

use crate::accounts::secrets::{self, Slot};
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::models::{AccountConfig, AutoReply, MailProtocol};
use crate::{Core, jmap};

const UNSUPPORTED: &str = "Automatic replies can be set here only for JMAP accounts without \
     their own Sieve scripts. Use the provider's own settings for this account.";

impl Core {
    async fn auto_reply_connection(
        &self,
        account_id: i64,
    ) -> Result<jmap::client::ConnectedClient> {
        let config: AccountConfig = self
            .db
            .read(move |conn| repo::accounts::get_config(conn, account_id))
            .await?
            .ok_or_else(|| CoreError::NotFound("account".into()))?;
        if config.mail_protocol != MailProtocol::Jmap {
            return Err(CoreError::Other(UNSUPPORTED.into()));
        }
        let secret =
            secrets::load_async(self.credentials.clone(), account_id, Slot::Password).await?;
        let connected = jmap::client::connect(&config, &secret).await?;
        if !jmap::vacation::offered(&connected) {
            return Err(CoreError::Other(UNSUPPORTED.into()));
        }
        Ok(connected)
    }

    /// Whether this account's automatic replies can be set from here.
    pub async fn auto_reply_supported(&self, account_id: i64) -> bool {
        self.auto_reply_connection(account_id).await.is_ok()
    }

    /// The account's automatic replies as its server keeps them.
    pub async fn auto_reply(&self, account_id: i64) -> Result<AutoReply> {
        jmap::vacation::read(&self.auto_reply_connection(account_id).await?).await
    }

    /// Save `reply` on the account's server; returns it as the server keeps it
    /// now (whole seconds).
    pub async fn set_auto_reply(&self, account_id: i64, reply: AutoReply) -> Result<AutoReply> {
        if reply.text.chars().count() > 20_000 || reply.subject.chars().count() > 500 {
            return Err(CoreError::Other(
                "The reply or its subject is too long".into(),
            ));
        }
        if reply
            .starts_at
            .zip(reply.ends_at)
            .is_some_and(|(start, end)| end < start)
        {
            return Err(CoreError::Other(
                "The replies cannot end before they start".into(),
            ));
        }
        jmap::vacation::save(&self.auto_reply_connection(account_id).await?, &reply).await
    }
}

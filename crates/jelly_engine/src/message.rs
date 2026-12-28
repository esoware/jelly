use jelly_core::{CoreError, SecretText};

use crate::{WalletEngine, derive};

const TARGET: &str = "jelly::engine::message";

impl WalletEngine {
    /// Proves control of the address and moves nothing.
    pub async fn sign_message(
        &self,
        address_id: i64,
        text: String,
        password: SecretText,
    ) -> Result<String, CoreError> {
        let session = self.require_session().await?;
        let row = self.require_row(session.wallet_id(), address_id).await?;
        if text.is_empty() {
            return Err(CoreError::invalid_input("Enter the message to sign."));
        }
        session.verify_password(password).await?;
        let signature = session
            .derive(move |session| {
                derive::verify_row(session, &row)?;
                let key = derive::resolve_key(session, &row)?;
                let script = derive::script_of(session, &row)?;
                Ok::<_, CoreError>(session.entry(row.chain).sign_message(&key, script, &text)?)
            })
            .await?;
        tracing::info!(target: TARGET, address_id, "message signed");
        Ok(signature)
    }
}

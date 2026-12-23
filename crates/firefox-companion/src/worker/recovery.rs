//! Firefox form-control recovery and credential fill.
use super::*;
use worker_pool::control_action_fill::ControlActionAdapter;

impl FirefoxCompanionWorker {
    pub(super) async fn recover_control(
        &self,
        page_id: &PageId,
        target: &FormControlTarget,
        require_visible: bool,
        _activated: bool,
    ) -> Result<Option<(FirefoxPreparedControl, FormControl)>, CommandError> {
        match self.resolve(page_id, target, require_visible).await {
            Ok(prepared) => Ok(self
                .describe(&prepared, target)
                .await
                .ok()
                .flatten()
                .map(|control| (prepared, control))),
            Err(_) => Ok(None),
        }
    }

    pub(super) async fn fill_control_credential(
        &self,
        page_id: &PageId,
        prepared: &FirefoxPreparedControl,
        _target: &FormControlTarget,
        name: &str,
    ) -> Result<(), CommandError> {
        let origin = self.context_origin(&prepared.context).await?;
        let credential = worker_pool::credentials::select(&self.credentials, name, &origin)?;
        let secret = worker_pool::credentials::resolve(credential).await?;
        if self.context_origin(&prepared.context).await? != origin {
            return Err(driver_error(
                ErrorCode::PolicyDenied,
                "the field's page changed origin while its credential was read",
                false,
            ));
        }
        self.evaluate_control_script(page_id, &prepared.spec, &secret.fill_script())
            .await?;
        Ok(())
    }
}

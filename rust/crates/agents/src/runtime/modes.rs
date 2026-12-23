//! The mode a new agent starts in, and what an agent may give the ones it starts.

use paseo_core::{ApiError, ApiResult};
use paseo_plugin::modes::{ModePrivilege, NewMode, check_ceiling, resolve};

use super::Agents;
use crate::api::PROBE_WAIT;

impl Agents {
    /// The mode a new agent on `provider` starts in, `None` for the provider's default. `parent`
    /// is the calling agent's provider and mode; the new agent never gets more than it has.
    pub(crate) async fn start_mode(
        &self,
        provider: &str,
        requested: Option<String>,
        parent: Option<(String, Option<String>)>,
        unattended: bool,
    ) -> ApiResult<Option<String>> {
        self.providers.require_enabled(provider)?;
        let requested = requested.filter(|m| !m.trim().is_empty());
        let parent = parent.map(|(id, mode)| self.providers.privilege(&id, mode));
        let crosses = parent.as_ref().is_some_and(|p| p.provider != provider);
        let (mut offered, mut all) = self.providers.offered_modes(provider);
        if offered.is_empty() && !all && requested.is_none() && (unattended || crosses) {
            // As TS waits for the provider's snapshot.
            self.provider_catalog(Some(PROBE_WAIT)).await;
            (offered, all) = self.providers.offered_modes(provider);
        }
        // An incomplete list can name an unattended mode, but not rule out a mode.
        let known = all || (requested.is_none() && !offered.is_empty());
        // An id the provider declares passes even when the session lists it under another name
        // (codex-acp's `agent` on the app-server).
        let declared = requested.as_ref().is_some_and(|m| {
            let asked = self.providers.privilege(provider, Some(m.clone()));
            asked.permission.is_some()
        });
        let mode = resolve(NewMode {
            requested: requested.as_deref(),
            provider,
            parent: parent.as_ref(),
            unattended,
            offered: (known && !declared).then_some(offered.as_slice()),
        })
        .map_err(ApiError::bad_request)?;
        if let Some(parent) = &parent {
            let target: ModePrivilege = self.providers.privilege(provider, mode.clone());
            check_ceiling(parent, &target).map_err(ApiError::forbidden)?;
        }
        Ok(mode)
    }
}

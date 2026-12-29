//! Shared application state.

use std::sync::Arc;

use crate::config::Config;
use crate::db::{FactsCache, RelayData, TriageRows};
use crate::media::MediaStore;
use crate::usage::history::UsageHistory;
use crate::usage::UsageService;

/// What every handler needs.
#[derive(Clone)]
pub struct AppState {
    /// Configuration.
    pub config: Arc<Config>,
    /// Relay database reader.
    pub relay: Arc<dyn RelayData>,
    /// Quota feed cache.
    pub usage: Arc<UsageService>,
    /// Saved quota snapshots.
    pub history: Arc<UsageHistory>,
    /// Relay media bucket reader, when configured.
    pub media: Option<Arc<dyn MediaStore>>,
    /// Google Drive video, when configured.
    pub drive: Option<Arc<crate::drive::Drive>>,
    /// Shared lightweight change sampler.
    pub changes: Arc<crate::changes::ChangeService>,
    /// Saved thread titles and the titling queue.
    pub titles: Arc<crate::titles::TitleService>,
    /// APNs sender, once configured.
    pub push: Arc<crate::push::PushService>,
    /// Agent desktop live view; off unless configured.
    pub desktop: crate::desktop::DesktopService,
    /// TVs and other displays.
    pub displays: Arc<crate::displays::Displays>,
    /// Explicit recurring jobs, disabled without an inventory.
    pub jobs: crate::jobs::JobsService,
    /// systemd user units (agent state and restarts).
    pub units: Arc<dyn crate::units::UnitControl>,
    /// One agent restart at a time, with a per-agent cooldown.
    pub restarts: Arc<crate::agents::RestartGate>,
    /// hive-agentd, for `/api/hosted/*`; off unless configured.
    pub agentd: Option<Arc<crate::routes::hosted_routes::AgentdClient>>,
    /// Shared few-second cache of relay triage rows for GET /api/triage.
    pub triage_facts: Arc<FactsCache<TriageRows>>,
    /// Shared one-minute cache of recipient use rows for GET /api/agent-tiles.
    pub recipient_uses: Arc<FactsCache<Vec<String>>>,
}

impl AppState {
    /// Assemble state from its parts.
    pub fn new(config: Config, relay: Arc<dyn RelayData>) -> Self {
        let displays = crate::displays::Displays::from_config(&config);
        Self {
            displays: Arc::new(displays),
            history: Arc::new(UsageHistory::new(config.usage_history_path())),
            config: Arc::new(config),
            relay,
            usage: Arc::new(UsageService::new()),
            media: None,
            drive: None,
            changes: Arc::new(crate::changes::ChangeService::default()),
            titles: Arc::new(crate::titles::TitleService::default()),
            push: Arc::new(crate::push::PushService::default()),
            desktop: crate::desktop::DesktopService::disabled(),
            jobs: crate::jobs::JobsService::default(),
            units: Arc::new(crate::units::SystemctlUser),
            restarts: Arc::new(crate::agents::RestartGate::default()),
            agentd: None,
            triage_facts: Arc::new(FactsCache::new(crate::db::facts_cache::TRIAGE_FACTS_TTL_MS)),
            recipient_uses: Arc::new(FactsCache::new(crate::agent_tiles::USES_TTL_MS)),
        }
    }

    /// Serve the agent desktop through this service.
    pub fn with_desktop(mut self, desktop: crate::desktop::DesktopService) -> Self {
        self.desktop = desktop;
        self
    }

    /// Control agent units through `units` (tests pass a recorder).
    pub fn with_units(mut self, units: Arc<dyn crate::units::UnitControl>) -> Self {
        self.units = units;
        self
    }

    /// Serve thread media from this store.
    pub fn with_media(mut self, media: Arc<dyn MediaStore>) -> Self {
        self.media = Some(media);
        self
    }
}

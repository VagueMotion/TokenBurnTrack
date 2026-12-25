pub mod config;
pub mod lock;
pub mod peer_sync;
pub mod pipeline;
pub mod price_seed;
pub mod recompute;
pub mod registry;
pub mod scheduler;

pub use config::{CollectorConfig, ConfigError, SyncTarget, default_config_path};
pub use lock::{CollectorLock, LockAttempt};
pub use peer_sync::{PeerSyncReport, PeerSyncResult};
pub use pipeline::{
    Collector, IngestFinished, PriceSeeder, RunError, RunOutcome, RunReport, trigger_name,
};
pub use registry::{Registry, ResolvedAdapter, builtin_adapters};
pub use tbt_store::RunTrigger;

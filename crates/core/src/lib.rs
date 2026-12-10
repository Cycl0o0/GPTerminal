//! The ground every GPTerminal crate above `gpterminal-exec` stands on:
//! where state lives, what the settings are, how failures are reported, how
//! secrets are kept out of anything that leaves the process.

pub mod diff;
pub mod env;
pub mod error;
pub mod fence;
pub mod fsutil;
pub mod history;
pub mod http;
pub mod integration;
pub mod memory;
pub mod paths;
pub mod pricing;
pub mod redact;
pub mod session;
pub mod settings;
pub mod suggest;
pub mod system;
pub mod usage;

pub use env::{Env, MapEnv, ProcessEnv};
pub use error::{Explain, Failure};
pub use memory::MemoryStore;
pub use paths::Paths;
pub use redact::Redactor;
pub use session::{Session, SessionKind, SessionStore};
pub use settings::{EndpointKind, Secret, Settings, SettingsStore};
pub use system::{Clock, SystemInfo};
pub use usage::{BudgetExceeded, NoUsage, TokenUsage, UsageSink, UsageTracker};

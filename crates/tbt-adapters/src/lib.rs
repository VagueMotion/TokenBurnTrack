pub mod discover;

#[cfg(any(
    feature = "opencode",
    feature = "cursor",
    feature = "antigravity",
    feature = "zed",
    feature = "goose",
    feature = "openclaw",
    feature = "hermes_agent"
))]
mod sqlite;

#[cfg(any(feature = "cursor", feature = "antigravity"))]
mod uri;

#[cfg(feature = "claude_code")]
pub mod claude_code;

#[cfg(feature = "claude_code")]
pub use claude_code::ClaudeCodeAdapter;

#[cfg(feature = "codex")]
pub mod codex;

#[cfg(feature = "codex")]
pub use codex::CodexAdapter;

#[cfg(feature = "opencode")]
pub mod opencode;

#[cfg(feature = "opencode")]
pub use opencode::OpenCodeAdapter;

#[cfg(feature = "cursor")]
pub mod cursor;

#[cfg(feature = "cursor")]
pub use cursor::CursorAdapter;

#[cfg(any(
    feature = "cursor",
    feature = "copilot_cli",
    feature = "grok_build",
    feature = "antigravity",
    feature = "zed",
    feature = "goose",
    feature = "hermes_agent",
    feature = "trae_cli"
))]
mod models;

#[cfg(feature = "copilot_cli")]
pub mod copilot_cli;

#[cfg(feature = "copilot_cli")]
pub use copilot_cli::CopilotCliAdapter;

#[cfg(feature = "antigravity")]
mod proto;

#[cfg(feature = "antigravity")]
pub mod antigravity;

#[cfg(feature = "antigravity")]
pub use antigravity::AntigravityAdapter;

#[cfg(feature = "lmstudio")]
pub mod lmstudio;

#[cfg(feature = "lmstudio")]
pub use lmstudio::LmStudioAdapter;

#[cfg(feature = "zed")]
pub mod zed;

#[cfg(feature = "zed")]
pub use zed::ZedAdapter;

#[cfg(feature = "goose")]
pub mod goose;

#[cfg(feature = "goose")]
pub use goose::GooseAdapter;

#[cfg(feature = "deepseek_harness")]
pub mod deepseek_harness;

#[cfg(feature = "deepseek_harness")]
pub use deepseek_harness::DeepSeekHarnessAdapter;

#[cfg(feature = "openclaw")]
pub mod openclaw;

#[cfg(feature = "openclaw")]
pub use openclaw::OpenClawAdapter;

#[cfg(feature = "hermes_agent")]
pub mod hermes_agent;

#[cfg(feature = "hermes_agent")]
pub use hermes_agent::HermesAgentAdapter;

#[cfg(feature = "gemini_cli")]
pub mod gemini_cli;

#[cfg(feature = "gemini_cli")]
pub use gemini_cli::GeminiCliAdapter;

#[cfg(feature = "grok_build")]
pub mod grok_build;

#[cfg(feature = "grok_build")]
pub use grok_build::GrokBuildAdapter;

#[cfg(feature = "pi")]
pub mod pi;

#[cfg(feature = "pi")]
pub use pi::PiAdapter;

#[cfg(feature = "oh_my_pi")]
pub mod oh_my_pi;

#[cfg(feature = "oh_my_pi")]
pub use oh_my_pi::OhMyPiAdapter;

#[cfg(feature = "trae_cli")]
pub mod trae_cli;

#[cfg(feature = "trae_cli")]
pub use trae_cli::TraeCliAdapter;

#[cfg(feature = "generic_jsonl")]
pub mod generic_jsonl;

#[cfg(feature = "generic_jsonl")]
pub use generic_jsonl::{GenericJsonlAdapter, GenericJsonlConfig};

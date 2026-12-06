//! Background tasks: what an agent's session left running outside its turn. Each provider's own
//! source runs behind [`paseo_plugin::BackgroundTasks`] ([`claude`], [`codex`], or a plugin's);
//! the runtime watches a live session through it and the agent lists the `background_tasks`
//! capability when the watch started. Nothing outside these implementations knows where a
//! provider's tasks come from.

pub mod claude;
pub mod codex;

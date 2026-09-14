//! The terminal presentation of a turn: the activity a shell turn draws on
//! stderr while the model works, and the rendering of a recorded turn.

mod inspection;
pub mod line;
mod renderer;
mod summary;
pub(crate) mod terminal;

pub use crate::interpreter::{
    ActivityKind, CommandOutcome, CommandResult, InterpreterActivity, InterpreterEvent, TurnOutcome,
};
pub use inspection::render_inspection;
pub use renderer::{OutputStyle, ReplRenderer};
pub use summary::{DetailHint, HumanTurnPresenter, PresentationMode};

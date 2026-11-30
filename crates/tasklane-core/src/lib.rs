//! Domain rules shared by every tasklane service.
//!
//! Nothing here does I/O. The state machine and the risk-level rule are
//! pure functions so they can be tested exhaustively.

pub mod floor;
pub mod level;
pub mod order;
pub mod paths;
pub mod review;
pub mod state;

pub use floor::floor_from_text;
pub use level::Level;
pub use order::{depends_on, score as priority_score, NORMAL as NORMAL_PRIORITY};
pub use paths::protected_hits;
pub use review::{
    decide as decide_review, Finding, Outcome as ReviewOutcome, CATEGORIES as REVIEW_CATEGORIES,
};
pub use state::{transition, Actor, State, TransitionError};

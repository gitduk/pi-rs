//! Press-to-release gesture state machine, keeping active press identity
//! separate from multi-click timing.

use std::time::{Duration, Instant};

use ratatui::layout::Position;

use super::{Hit, Target};
use crate::tui::Ui;
use crate::tui::call::CommandRow;
use crate::tui::row::ClickSource;
use crate::tui::select::Point;
use crate::tui::view::View;

// Presses closer than this on one cell count as one double or triple click.
const MULTI_CLICK: Duration = Duration::from_millis(400);

/// Stable identity of a clickable target captured when a button press begins.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum PressTarget {
    /// Background command drawer row identified by command ID.
    Command { id: u64 },
    /// The scrollback position and the content shown there when pressed.
    Scrollback {
        idx: usize,
        line: usize,
        source: ClickSource,
        more: bool,
    },
    /// Reading page line index.
    PageText { line: usize },
}

/// What a selectable press records when it starts.
pub(super) struct PressSpec {
    target: Option<PressTarget>,
    single_only: bool,
}

/// An in-flight left press waiting for drag or release.
#[derive(Clone, Debug)]
struct ActivePress {
    at: Point,
    target: Option<PressTarget>,
    moved: bool,
}

/// Previous click record for multi-click detection, independent of `active`.
#[derive(Clone, Copy, Debug)]
struct LastClick {
    at: Point,
    when: Instant,
    count: u8,
}

/// Pure gesture tracker: produces press/release outcomes without performing
/// clipboard, flash, or open side effects.
#[derive(Default)]
pub(in crate::tui) struct Gesture {
    active: Option<ActivePress>,
    last_click: Option<LastClick>,
}

/// Outcome returned when a press begins on a selectable target.
pub(super) enum PressOutcome {
    /// Double-click selected a unit or word immediately.
    SelectWord,
    /// Triple-click selected the whole logical line immediately.
    SelectLine,
    /// Waiting for drag or release.
    Pending,
}

/// Outcome returned when a left button is released.
pub(super) enum ReleaseOutcome {
    /// No active press, cancelled, or release no longer matches the pressed target.
    None,
    /// A drag finished; copy the current selection only.
    CopySelection,
    /// A single click finished on the same target that was pressed.
    Click(PressTarget),
}

impl Gesture {
    /// Cancel any in-flight press and multi-click chain.
    pub(in crate::tui) fn cancel(&mut self) {
        self.active = None;
        self.last_click = None;
    }

    /// Record a new press on a selectable target at `at`.
    pub(super) fn press(&mut self, at: Point, spec: PressSpec, now: Instant) -> PressOutcome {
        let count = match self.last_click {
            Some(prev)
                if !spec.single_only
                    && prev.at == at
                    && now.duration_since(prev.when) < MULTI_CLICK =>
            {
                (prev.count % 3) + 1
            }
            _ => 1,
        };
        self.last_click = if spec.single_only {
            None
        } else {
            Some(LastClick {
                at,
                when: now,
                count,
            })
        };
        self.active = Some(ActivePress {
            at,
            target: if count == 1 { spec.target } else { None },
            moved: false,
        });
        match count {
            2 => PressOutcome::SelectWord,
            3 => PressOutcome::SelectLine,
            _ => PressOutcome::Pending,
        }
    }

    /// Update the active press during a drag; returns the anchor when dragging.
    pub(super) fn drag(&mut self, head: Point) -> Option<Point> {
        let active = self.active.as_mut()?;
        if head != active.at {
            active.moved = true;
            // A drag breaks any multi-click chain so a subsequent click starts at 1.
            self.last_click = None;
        }
        active.moved.then_some(active.at)
    }

    /// Consume the active press on release and decide the gesture outcome.
    pub(super) fn release(&mut self, spec: Option<PressSpec>) -> ReleaseOutcome {
        let Some(active) = self.active.take() else {
            return ReleaseOutcome::None;
        };
        if active.moved {
            return ReleaseOutcome::CopySelection;
        }
        match (active.target, spec.and_then(|s| s.target)) {
            (Some(pressed), Some(released)) if pressed == released => {
                ReleaseOutcome::Click(pressed)
            }
            (Some(_), _) => {
                self.last_click = None;
                ReleaseOutcome::None
            }
            _ => ReleaseOutcome::None,
        }
    }
}

impl Ui {
    /// Extract the stable press specification for a selectable `Hit`.
    pub(super) fn press_spec(&self, view: &View, pos: Position, hit: Hit) -> Option<PressSpec> {
        let target = match hit {
            Hit::Command {
                action: Some(CommandRow::BackgroundCommand { id, .. }),
                ..
            } => Some(PressTarget::Command { id }),
            Hit::Command { .. }
            | Hit::Jobs
            | Hit::Statusline
            | Hit::Flash { more: false }
            | Hit::Session { index: None } => None,
            Hit::PageText { line, .. } => Some(PressTarget::PageText { line }),
            Hit::History {
                target: Target::Scrollback(idx, line),
                ..
            } => view
                .surface
                .scrollback
                .get(idx)?
                .click_source(line)
                .map(|source| PressTarget::Scrollback {
                    idx,
                    line,
                    source,
                    more: self.on_more_hint(pos),
                }),
            _ => return None,
        };
        Some(PressSpec {
            target,
            single_only: matches!(
                hit,
                Hit::Command {
                    action: Some(_),
                    ..
                }
            ),
        })
    }
}

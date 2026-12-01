//! The colours the TUI paints figures with, defined once.
//!
//! The model-mapping table and the request log report the same four
//! quantities of tokens, so a quantity's colour is decided here and
//! both views ask this module for it. A figure then means the same
//! thing wherever it appears.

use ratatui::style::{Color, Style};

/// A quantity of tokens the dashboard reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenQuantity {
    /// Tokens sent to the model.
    Input,
    /// Tokens the model produced.
    Output,
    /// Reasoning ("thinking") tokens.
    Reasoning,
    /// Prompt-cache traffic, read or written.
    Cache,
}

impl TokenQuantity {
    /// The colour this quantity is drawn in.
    pub fn color(self) -> Color {
        match self {
            Self::Input => Color::Green,
            Self::Output => Color::Red,
            Self::Reasoning => Color::Yellow,
            Self::Cache => Color::Cyan,
        }
    }

    /// The style a figure of this quantity is drawn in.
    pub fn style(self) -> Style {
        Style::default().fg(self.color())
    }
}

/// A tool call's outcome is the only part of a tool row that changes
/// meaning from row to row, so it carries the colour; the rest of the
/// row is structure.
pub const TOOL_OK_COLOR: Color = Color::Green;
pub const TOOL_ERROR_COLOR: Color = Color::Red;
pub const TOOL_WARN_COLOR: Color = Color::Yellow;
pub const TOOL_DIM_COLOR: Color = Color::DarkGray;

#[cfg(test)]
mod tests;

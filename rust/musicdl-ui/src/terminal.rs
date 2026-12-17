use crossterm::{
    cursor::Show,
    event::{DisableBracketedPaste, EnableBracketedPaste},
    execute,
};
use musicdl_core::error::{Error, Result};
use std::io::{self, IsTerminal};

pub(crate) struct TerminalGuard;
impl TerminalGuard {
    pub fn enter() -> Result<(Self, ratatui::DefaultTerminal)> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(Error::new(
                "INTERACTIVE_REQUIRED",
                "This action needs an interactive terminal. Use explicit CLI flags.",
            ));
        }
        let guard = Self;
        let terminal = ratatui::try_init()?;
        execute!(io::stdout(), EnableBracketedPaste)?;
        Ok((guard, terminal))
    }
}
impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), DisableBracketedPaste, Show);
        ratatui::restore();
    }
}

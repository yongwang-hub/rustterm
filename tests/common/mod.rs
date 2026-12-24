use rustterm::TerminalEmulator;
use rustterm::model::TerminalSize;

pub fn terminal(columns: u16, rows: u16) -> TerminalEmulator {
    TerminalEmulator::new(TerminalSize {
        columns,
        rows,
        cell_width: 8,
        cell_height: 20,
    })
    .unwrap_or_else(|error| panic!("create terminal: {error}"))
}

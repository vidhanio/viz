use crossterm::event::Event;
use viz_app::ThreadKey;
#[derive(Debug)]
pub enum Msg {
    Input(Event),
    Open(ThreadKey),
    Refresh,
    Rendered(crate::Geometry),
    Restore(String),
    Edited(String),
    Notice(String),
}

use viz_app::{
    EnvId, ThreadKey,
    protocol::{QuestionAnswer, RequestId},
};
#[derive(Debug)]
pub enum Effect {
    Open(ThreadKey),
    Close(ThreadKey),
    Send(ThreadKey),
    Stop(ThreadKey),
    Older(ThreadKey),
    Answer(ThreadKey, RequestId, QuestionAnswer),
    Launch(EnvId),
    Save(String),
    Restore,
    Editor(String),
    Quit,
}

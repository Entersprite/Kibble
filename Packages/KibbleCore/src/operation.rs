/// Interprets the open ledger state vocabulary. Only an accepted operation
/// may proceed to a new provider dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum State {
    Unknown = 0,
    Accepted,
    Dispatching,
    Succeeded,
    Failed,
}

impl State {
    pub fn from_wire(value: &[u8]) -> Self {
        match value {
            b"accepted" => Self::Accepted,
            b"dispatching" => Self::Dispatching,
            b"succeeded" => Self::Succeeded,
            b"failed" => Self::Failed,
            _ => Self::Unknown,
        }
    }
}

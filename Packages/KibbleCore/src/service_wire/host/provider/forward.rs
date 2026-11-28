use super::fields::Fields;
use crate::storage::Error;

/// The only client-supplied fields used to resolve a forward.
pub(super) struct ForwardAddress<'a> {
    pub conversation: &'a str,
    pub thread: &'a str,
    pub id: &'a str,
    pub deleted: bool,
}

impl<'a> ForwardAddress<'a> {
    pub fn from_command(command: Fields<'a>) -> Result<Option<Self>, Error> {
        let Some(content) = command.value("content") else {
            return Ok(None);
        };
        let Some(source) = Fields::new(content)?.value("forwardSource") else {
            return Ok(None);
        };
        let source = Fields::new(source)?;
        Ok(Some(Self {
            conversation: source.text("conversation")?,
            thread: source.text("thread")?,
            id: source.text("id")?,
            deleted: source.boolean("isDeleted")?.unwrap_or(false),
        }))
    }
}

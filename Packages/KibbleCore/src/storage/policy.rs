use super::{Bind, Error, Storage};

pub enum RegistryPolicy<'a> {
    Personal {
        principal: &'a [u8],
        identity: &'a [u8],
    },
    Default {
        principal: &'a [u8],
    },
}

impl Storage<'_> {
    pub fn registry_policy(
        &self,
        target: &RegistryPolicy<'_>,
        read: impl FnOnce(&[u8]) -> Result<(), Error>,
    ) -> Result<i64, Error> {
        let mut select = match target {
            RegistryPolicy::Personal {
                principal,
                identity,
            } => self.db.statement(
                c"SELECT CASE WHEN typeof(revision) = 'integer' THEN revision END, settings
                FROM personalPolicy WHERE principal = ? AND identity = ?",
                &[Bind::Text(principal), Bind::Text(identity)],
            )?,
            RegistryPolicy::Default { principal } => self.db.statement(
                c"SELECT CASE WHEN typeof(revision) = 'integer' THEN revision END, settings
                FROM defaultPolicy WHERE principal = ?",
                &[Bind::Text(principal)],
            )?,
        };
        let Some(mut row) = select.step()? else {
            return Ok(0);
        };
        let revision = row.optional_int(0).ok_or(Error::Codec)?;
        read(row.blob(1)?.ok_or(Error::Codec)?)?;
        Ok(revision)
    }

    /// Validate the stored settings through the caller's codec before relying on
    /// their revision. The personal token protects both settings and shared defaults.
    pub fn write_registry_policy(
        &mut self,
        target: &RegistryPolicy<'_>,
        expected: &[u8],
        settings: &[u8],
        mut validate: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<i64, Error> {
        self.db.require_transaction()?;
        if settings.len() > 1024 * 1024 {
            return Err(Error::FrameTooLarge);
        }
        let previous = self.registry_policy(target, &mut validate)?;
        let defaults = match *target {
            RegistryPolicy::Personal { principal, .. } => {
                self.registry_policy(&RegistryPolicy::Default { principal }, validate)?
            }
            RegistryPolicy::Default { .. } => 0,
        };
        if !revision_matches(expected, previous, defaults) {
            return Err(Error::RevisionConflict);
        }
        let next = previous.checked_add(1).ok_or(Error::Overloaded)?;
        match target {
            RegistryPolicy::Personal { principal, identity } => self.db.execute(
                c"INSERT INTO personalPolicy (principal, identity, revision, settings) VALUES (?, ?, ?, ?)
                ON CONFLICT(principal, identity) DO UPDATE SET revision = excluded.revision, settings = excluded.settings",
                &[Bind::Text(principal), Bind::Text(identity), Bind::Int(next), Bind::Blob(settings)],
            )?,
            RegistryPolicy::Default { principal } => self.db.execute(
                c"INSERT INTO defaultPolicy (principal, revision, settings) VALUES (?, ?, ?)
                ON CONFLICT(principal) DO UPDATE SET revision = excluded.revision, settings = excluded.settings",
                &[Bind::Text(principal), Bind::Int(next), Bind::Blob(settings)],
            )?,
        }
        Ok(next)
    }

    pub fn forget_registry_policy(
        &mut self,
        principal: &[u8],
        identity: &[u8],
    ) -> Result<(), Error> {
        self.db.require_transaction()?;
        self.db.execute(
            c"DELETE FROM personalPolicy WHERE principal = ? AND identity = ?",
            &[Bind::Text(principal), Bind::Text(identity)],
        )?;
        Ok(())
    }
}

fn revision_matches(expected: &[u8], personal: i64, defaults: i64) -> bool {
    let Some(remaining) = strip_decimal(expected, personal) else {
        return false;
    };
    if defaults == 0 {
        return remaining.is_empty();
    }
    remaining
        .strip_prefix(b":")
        .and_then(|shared| strip_decimal(shared, defaults))
        == Some(&[])
}

fn strip_decimal(expected: &[u8], value: i64) -> Option<&[u8]> {
    let mut digits = [0u8; 20];
    let mut offset = digits.len();
    let mut magnitude = value.unsigned_abs();
    loop {
        offset -= 1;
        digits[offset] = b'0' + (magnitude % 10) as u8;
        magnitude /= 10;
        if magnitude == 0 {
            break;
        }
    }
    if value < 0 {
        offset -= 1;
        digits[offset] = b'-';
    }
    expected.strip_prefix(&digits[offset..])
}

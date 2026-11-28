use super::{Bind, Error, Storage};

pub struct Member<'a> {
    pub id: &'a [u8],
    pub kind: &'a [u8],
    pub name: Option<&'a [u8]>,
    pub email: Option<&'a [u8]>,
    pub avatar: Option<&'a [u8]>,
    pub presence: Option<&'a [u8]>,
    pub dnd_until: Option<f64>,
    pub status: Option<&'a [u8]>,
    pub calendar: Option<&'a [u8]>,
}

pub enum MemberClaim<'a> {
    Presence {
        value: &'a [u8],
        dnd_until: Option<f64>,
    },
    Status(Option<&'a [u8]>),
    Calendar(Option<&'a [u8]>),
}

impl Storage<'_> {
    pub fn upsert_member(&mut self, member: &Member<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        // A directory snapshot without claims says nothing about the values already stored.
        // Presence and its expiry are supplied or carried forward as a pair.
        self.db.execute(c"INSERT INTO member (
                id, kind, displayName, email, avatarURL, presence, doNotDisturbUntil, status, calendar
            ) SELECT ?1, ?2, ?3, ?4, ?5, COALESCE(?6, old.presence),
                CASE WHEN ?6 IS NULL AND old.id IS NOT NULL THEN old.doNotDisturbUntil ELSE ?7 END,
                COALESCE(?8, old.status), COALESCE(?9, old.calendar)
            FROM (SELECT 1) LEFT JOIN member AS old ON old.id = ?1 WHERE true
            ON CONFLICT(id) DO UPDATE SET kind = excluded.kind, displayName = excluded.displayName,
                email = excluded.email, avatarURL = excluded.avatarURL, presence = excluded.presence,
                doNotDisturbUntil = excluded.doNotDisturbUntil, status = excluded.status, calendar = excluded.calendar",
            &[
                Bind::Text(member.id), Bind::Text(member.kind), member.name.map_or(Bind::Null, Bind::Text),
                member.email.map_or(Bind::Null, Bind::Text), member.avatar.map_or(Bind::Null, Bind::Text),
                member.presence.map_or(Bind::Null, Bind::Text), member.dnd_until.map_or(Bind::Null, Bind::Real),
                member.status.map_or(Bind::Null, Bind::Text), member.calendar.map_or(Bind::Null, Bind::Text),
            ],
        )?;
        Ok(())
    }

    pub fn set_member_claim(&mut self, member: &[u8], claim: MemberClaim<'_>) -> Result<(), Error> {
        self.db.require_transaction()?;
        let (sql, value) = match claim {
            MemberClaim::Presence { value, dnd_until } => {
                self.db.execute(
                    c"UPDATE member SET presence = ?, doNotDisturbUntil = ? WHERE id = ?",
                    &[
                        Bind::Text(value),
                        dnd_until.map_or(Bind::Null, Bind::Real),
                        Bind::Text(member),
                    ],
                )?;
                return Ok(());
            }
            MemberClaim::Status(value) => (c"UPDATE member SET status = ? WHERE id = ?", value),
            MemberClaim::Calendar(value) => (c"UPDATE member SET calendar = ? WHERE id = ?", value),
        };
        self.db.execute(
            sql,
            &[value.map_or(Bind::Null, Bind::Text), Bind::Text(member)],
        )?;
        Ok(())
    }
}

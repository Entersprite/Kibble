use super::{
    Error,
    Value::{self, Bytes, Message, PackedSources},
    dcrpc, emit, fields, repeated, valid,
};
use crate::protobuf::read_varint;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct VideoSource {
    pub primary: u32,
    /// Zero represents an absent retransmission source at the platform boundary.
    pub retransmission: u32,
}

impl VideoSource {
    pub(super) fn valid(self) -> bool {
        self.primary != 0 && self.primary != self.retransmission
    }

    pub(super) fn shares_source(self, other: Self) -> bool {
        self.primary == other.primary
            || self.primary == other.retransmission
            || (self.retransmission != 0
                && (self.retransmission == other.primary
                    || self.retransmission == other.retransmission))
    }

    pub fn write(self, mut write: impl FnMut(&[u8])) -> Result<(), Error> {
        self.with_fields(|values| emit(values, &mut write))
    }

    pub(super) fn with_fields(self, use_fields: impl FnOnce(&[Value<'_>])) -> Result<(), Error> {
        if !self.valid() {
            return Err(Error::Malformed);
        }
        if self.retransmission == 0 {
            use_fields(&[PackedSources(1, &[self.primary])]);
        } else {
            let sources = [self.primary, self.retransmission];
            let pair = [Bytes(1, b"FID"), PackedSources(2, &sources)];
            use_fields(&[PackedSources(1, &sources), Message(2, &pair)]);
        }
        Ok(())
    }

    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        if data.len() > 10_000 {
            return Err(Error::Malformed);
        }
        valid(data)?;
        if fields(data).any(|(field, _)| {
            (field.number == 1 && !matches!(field.wire_type, 0 | 2))
                || (field.number == 2 && field.wire_type != 2)
        }) {
            return Err(Error::Malformed);
        }
        let values = sources(data, 1)?;
        let mut groups = repeated(data, 2);
        match (values, groups.next()) {
            ([primary, 0], None) if primary != 0 => Ok(Self {
                primary,
                retransmission: 0,
            }),
            ([first, second], Some(group))
                if second != 0 && first != second && groups.next().is_none() =>
            {
                if dcrpc::text(group, 1)? != "FID" {
                    return Err(Error::Malformed);
                }
                let [primary, retransmission] = sources(group, 2)?;
                if !((primary == first && retransmission == second)
                    || (primary == second && retransmission == first))
                {
                    return Err(Error::Malformed);
                }
                Ok(Self {
                    primary,
                    retransmission,
                })
            }
            _ => Err(Error::Malformed),
        }
    }
}

fn sources(data: &[u8], tag: u64) -> Result<[u32; 2], Error> {
    let mut values = [0; 2];
    let mut slots = values.iter_mut();
    let mut push = |value| {
        let id = u32::try_from(value)
            .ok()
            .filter(|&value| value != 0)
            .ok_or(Error::Malformed)?;
        *slots.next().ok_or(Error::Malformed)? = id;
        Ok(())
    };
    for (field, _) in fields(data).filter(|(field, _)| field.number == tag && field.wire_type == 0)
    {
        push(field.varint)?;
    }
    for packed in repeated(data, tag) {
        let mut rest = packed;
        while !rest.is_empty() {
            let (value, used) = read_varint(rest)
                .filter(|&(_, width)| width <= 5)
                .ok_or(Error::Malformed)?;
            push(value)?;
            rest = rest.get(used..).ok_or(Error::Malformed)?;
        }
    }
    Ok(values)
}

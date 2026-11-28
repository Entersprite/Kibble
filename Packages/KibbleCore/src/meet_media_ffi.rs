//! Media envelope and stream-control functions used synchronously by the host.

use crate::{
    meet_data::{Error, audio, media, utf8},
    meet_data_ffi::{Append, Slice, code},
};
use core::ffi::c_void;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_media_write(
    input: Slice,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: the host borrows the current configuration and consumes write segments.
    let (Some(data), Some(append)) = (unsafe { input.view() }, append) else {
        return 1;
    };
    code(media::write_session(data, |part| {
        // SAFETY: the segment stays live through this call.
        unsafe { append(context, part.as_ptr(), part.len()) };
    }))
}

#[repr(C)]
pub struct MediaSession {
    name: Slice,
    server_configuration: Slice,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_media_read(input: Slice) -> MediaSession {
    // SAFETY: returned slices borrow the input until the host copies them.
    let result = (unsafe { input.view() }).and_then(|data| media::session(data).ok());
    match result {
        Some(session) => MediaSession {
            name: Slice::text(session.name),
            server_configuration: Slice::bytes(session.server_configuration),
        },
        None => MediaSession {
            name: Slice::missing(),
            server_configuration: Slice::missing(),
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_media_activity_offers(
    gzip_captions: bool,
    context: *mut c_void,
    append: Option<Append>,
) {
    let Some(append) = append else { return };
    media::write_activity_offers(gzip_captions, |part| {
        // SAFETY: the host consumes each borrowed segment before returning.
        unsafe { append(context, part.as_ptr(), part.len()) };
    });
}

#[repr(C)]
#[derive(Default)]
pub struct Channel {
    id: u16,
    limit: u16,
    reliability: u8,
    present: bool,
    ordered: bool,
    gzip: bool,
}

impl From<Option<media::Channel>> for Channel {
    fn from(channel: Option<media::Channel>) -> Self {
        let Some(channel) = channel else {
            return Self::default();
        };
        let (reliability, limit) = match channel.reliability {
            media::Reliability::Reliable => (0, 0),
            media::Reliability::Lifetime(limit) => (1, limit),
            media::Reliability::Retransmits(limit) => (2, limit),
        };
        Self {
            id: channel.id,
            limit,
            reliability,
            present: true,
            ordered: channel.ordered,
            gzip: channel.compression == media::Compression::Gzip,
        }
    }
}

#[repr(C)]
pub struct Control {
    channel: Channel,
    failure: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_media_control(input: Slice) -> Control {
    // SAFETY: caller lends the validated buffer for this call only.
    let configuration = unsafe { input.view() }.ok_or(media::ChannelError::Configuration);
    match configuration.and_then(media::stream_control) {
        Ok(channel) => Control {
            channel: channel.into(),
            failure: 0,
        },
        Err(failure) => Control {
            channel: Channel::default(),
            failure: failure as u8,
        },
    }
}

#[repr(C)]
pub struct Activities {
    reactions: Channel,
    messages: Channel,
    captions: Channel,
    failure: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_media_activities(
    input: Slice,
    gzip_captions: bool,
) -> Activities {
    // SAFETY: caller lends the input for this call only.
    let configuration = unsafe { input.view() }.ok_or(media::ChannelError::Configuration);
    let (channels, failure) =
        match configuration.and_then(|data| media::activity_channels(data, gzip_captions)) {
            Ok(channels) => (channels, 0),
            Err(failure) => ([None; 3], failure as u8),
        };
    let [reactions, messages, captions] = channels;
    Activities {
        reactions: reactions.into(),
        messages: messages.into(),
        captions: captions.into(),
        failure,
    }
}

#[repr(C)]
pub struct AudioIdentity {
    session: Slice,
    conference: Slice,
    stream: Slice,
}

impl AudioIdentity {
    unsafe fn borrow(&self) -> Option<audio::Stream<'_>> {
        // SAFETY: all three parts are valid borrowed slices for this call.
        let (session, conference, stream) = unsafe {
            (
                self.session.view()?,
                self.conference.view()?,
                self.stream.view()?,
            )
        };
        audio::Stream::new(utf8(session)?, utf8(conference)?, utf8(stream)?).ok()
    }
}

#[repr(C)]
pub struct AudioCommand {
    request: u64,
    ssrc: u32,
    registration: bool,
    muted: bool,
}

impl AudioCommand {
    fn source(&self) -> Option<u32> {
        self.registration.then_some(self.ssrc)
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_audio_write(
    identity: AudioIdentity,
    command: AudioCommand,
    request_header: Slice,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    let Some(append) = append else {
        return code(Err(Error::InvalidIdentifier));
    };
    // SAFETY: caller borrows the identity and header for this write only.
    let Some((stream, header)) = (unsafe { identity.borrow().zip(request_header.view()) }) else {
        return code(Err(Error::InvalidIdentifier));
    };
    code(audio::write(
        &stream,
        command.source(),
        command.muted,
        command.request,
        header,
        |part| {
            // SAFETY: the host consumes the segment synchronously.
            unsafe { append(context, part.as_ptr(), part.len()) };
        },
    ))
}

#[repr(C)]
pub struct AudioConfirmation {
    status: u8,
    echo: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_audio_confirm(
    input: Slice,
    identity: AudioIdentity,
    command: AudioCommand,
) -> AudioConfirmation {
    // SAFETY: caller lends both inputs while parsing the response.
    let result = (unsafe { input.view().zip(identity.borrow()) })
        .ok_or(Error::Malformed)
        .and_then(|(data, stream)| {
            audio::confirm(
                data,
                &stream,
                command.source(),
                command.muted,
                command.request,
            )
        });
    AudioConfirmation {
        status: code(result.map(|_| ())),
        echo: result.unwrap_or_default(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_audio_matches(input: Slice, request: u64) -> bool {
    // SAFETY: the input is borrowed for this call only.
    (unsafe { input.view() }).is_some_and(|data| audio::matches_request(data, request))
}

//! Borrowed, synchronous platform bridge for addressed video stream control.

use crate::{
    meet_data::{Error, utf8, video_stream as video},
    meet_data_ffi::{Append, Slice, code},
};
use core::ffi::c_void;

#[repr(C)]
pub struct VideoContext {
    session: Slice,
    conference: Slice,
}

impl VideoContext {
    unsafe fn view(&self) -> Result<video::Context<'_>, Error> {
        // SAFETY: the platform borrows both context fields through this call.
        let (Some(session), Some(conference)) = (unsafe { self.session.view() }, unsafe {
            self.conference.view()
        }) else {
            return Err(Error::InvalidIdentifier);
        };
        let (Some(session), Some(conference)) = (utf8(session), utf8(conference)) else {
            return Err(Error::InvalidIdentifier);
        };
        video::Context::new(session, conference)
    }
}

#[repr(C)]
pub struct VideoCommand {
    request: u64,
    source: video::VideoSource,
    descriptor: Slice,
    kind: u8,
    enabled: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_context(context: VideoContext) -> u8 {
    // SAFETY: the calling platform supplies both borrowed context fields.
    code(unsafe { context.view() }.map(|_| ()))
}

fn sink(context: *mut c_void, append: Append) -> impl FnMut(&[u8]) {
    move |part| {
        // SAFETY: each segment remains live for the duration of its synchronous callback.
        unsafe { append(context, part.as_ptr(), part.len()) };
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_identity(
    context: VideoContext,
    direction: u64,
    stream: Slice,
    output: *mut c_void,
    append: Option<Append>,
) {
    // SAFETY: all views are provided by the caller and valid until this function returns.
    let (Ok(context), Some(stream), Some(append)) = (
        unsafe { context.view() },
        (unsafe { stream.view() }).and_then(utf8),
        append,
    ) else {
        return;
    };
    context.write_identity(direction, stream, sink(output, append));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_source_read(input: Slice) -> video::VideoSource {
    // SAFETY: the input is borrowed only while determining the SSRC pair.
    (unsafe { input.view() })
        .and_then(|input| video::VideoSource::parse(input).ok())
        .unwrap_or_default()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_source_write(
    source: video::VideoSource,
    output: *mut c_void,
    append: Option<Append>,
) -> u8 {
    let Some(append) = append else {
        return code(Err(Error::Malformed));
    };
    code(source.write(sink(output, append)))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_write(
    context: VideoContext,
    command: VideoCommand,
    header: Slice,
    output: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: all caller views are borrowed until the synchronous write completes.
    let (Ok(context), Some(header), Some(append)) =
        (unsafe { context.view() }, unsafe { header.view() }, append)
    else {
        return code(Err(Error::InvalidIdentifier));
    };
    let downstream;
    let request = match command.kind {
        0 => video::Request::Register {
            source: command.source,
            camera: command.enabled,
        },
        1 => video::Request::Mute {
            muted: command.enabled,
        },
        2 => video::Request::Search,
        3 => {
            // SAFETY: the descriptor remains live through this call.
            let Some(bytes) = (unsafe { command.descriptor.view() }) else {
                return code(Err(Error::Malformed));
            };
            let Ok(Some(value)) = video::downstream(&context, bytes) else {
                return code(Err(Error::Malformed));
            };
            downstream = value;
            video::Request::View {
                stream: &downstream,
                enabled: command.enabled,
            }
        }
        _ => return code(Err(Error::InvalidIdentifier)),
    };
    code(video::write(
        &context,
        request,
        command.request,
        header,
        sink(output, append),
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_confirm(
    input: Slice,
    context: VideoContext,
    source: video::VideoSource,
    request: u64,
    muted: bool,
    camera_present: bool,
    camera: bool,
) -> u8 {
    // SAFETY: all caller views are borrowed until the verification completes.
    let (Some(data), Ok(context)) = (unsafe { input.view() }, unsafe { context.view() }) else {
        return code(Err(Error::Malformed));
    };
    let source = (source.primary != 0).then_some(source);
    code(video::confirm(
        data,
        &context,
        source,
        muted,
        camera_present.then_some(camera),
        request,
    ))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_confirm_view(
    input: Slice,
    context: VideoContext,
    descriptor: Slice,
    request: u64,
) -> u8 {
    // SAFETY: all caller views are borrowed until the verification completes.
    let (Some(data), Ok(context), Some(descriptor)) =
        (unsafe { input.view() }, unsafe { context.view() }, unsafe {
            descriptor.view()
        })
    else {
        return code(Err(Error::Malformed));
    };
    let Ok(Some(stream)) = video::downstream(&context, descriptor) else {
        return code(Err(Error::Malformed));
    };
    code(video::confirm_view(data, &context, &stream, request))
}

#[repr(C)]
pub struct VideoRow {
    id: Slice,
    descriptor: Slice,
    device: Slice,
    source: video::VideoSource,
    muted: bool,
    camera: bool,
}

type VisitVideo = unsafe extern "C" fn(*mut c_void, *const VideoRow);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_downstreams(
    input: Slice,
    context: VideoContext,
    request: u64,
    output: *mut c_void,
    visit: Option<VisitVideo>,
) -> u8 {
    // SAFETY: the context and returned rows borrow the caller's data during this call.
    let (Some(data), Ok(context), Some(visit)) =
        (unsafe { input.view() }, unsafe { context.view() }, visit)
    else {
        return code(Err(Error::Malformed));
    };
    code(video::visit_video(data, &context, request, |row| {
        let row = VideoRow {
            id: Slice::text(row.id),
            descriptor: Slice::bytes(row.descriptor),
            device: row.device.map_or_else(Slice::missing, Slice::text),
            source: row.source,
            muted: row.muted,
            camera: row.camera,
        };
        // SAFETY: the row and slices remain live throughout the synchronous callback.
        unsafe { visit(output, &row) };
    }))
}

#[repr(C)]
pub struct DeviceAudio {
    device: Slice,
    ssrc: u32,
    mute_known: bool,
    muted: bool,
}

type VisitAudio = unsafe extern "C" fn(*mut c_void, *const DeviceAudio);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_device_audio(
    input: Slice,
    context: VideoContext,
    request: u64,
    output: *mut c_void,
    visit: Option<VisitAudio>,
) -> u8 {
    // SAFETY: the context and returned observations borrow the data during this call.
    let (Some(data), Ok(context), Some(visit)) =
        (unsafe { input.view() }, unsafe { context.view() }, visit)
    else {
        return code(Err(Error::Malformed));
    };
    code(video::visit_device_audio(data, &context, request, |row| {
        let row = DeviceAudio {
            device: Slice::text(row.device),
            ssrc: row.ssrc.unwrap_or_default(),
            mute_known: row.muted.is_some(),
            muted: row.muted.unwrap_or_default(),
        };
        // SAFETY: the row and slice remain live throughout the synchronous callback.
        unsafe { visit(output, &row) };
    }))
}

#[repr(C)]
pub struct AudioMute {
    status: u8,
    mute_known: bool,
    muted: bool,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_audio_mute(
    input: Slice,
    context: VideoContext,
    request: u64,
) -> AudioMute {
    // SAFETY: the inputs remain borrowed while parsing the response.
    let result = match (unsafe { input.view() }, unsafe { context.view() }) {
        (Some(data), Ok(context)) => video::remote_audio_muted(data, &context, request),
        _ => Err(Error::Malformed),
    };
    AudioMute {
        status: code(result.map(|_| ())),
        mute_known: matches!(result, Ok(Some(_))),
        muted: result.ok().flatten().unwrap_or_default(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_video_preferred(flags: Slice) -> usize {
    // SAFETY: the caller borrows the flags for this synchronous selection.
    let Some(flags) = (unsafe { flags.view() }) else {
        return usize::MAX;
    };
    video::preferred(flags.iter().map(|value| (value & 2 != 0, value & 1 != 0)))
        .unwrap_or(flags.len())
}

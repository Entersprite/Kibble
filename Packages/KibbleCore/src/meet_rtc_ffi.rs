//! Synchronous SDP and structured configuration conversion for platform peers.

use crate::{
    meet_data::{Error, rtc},
    meet_data_ffi::{Append, Slice, code},
};
use core::ffi::c_void;

#[repr(C)]
pub struct OfferResult {
    audio: Slice,
    data_mid: Slice,
    status: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_rtc_offer(
    sdp: Slice,
    suite: u8,
    collections: bool,
    stream_control: bool,
    context: *mut c_void,
    append: Option<Append>,
) -> OfferResult {
    // SAFETY: the caller lends the complete SDP for this call and any borrowed result consumption.
    let result = (unsafe { sdp.view() })
        .ok_or(Error::Malformed)
        .and_then(|sdp| {
            let append = append.ok_or(Error::Malformed)?;
            let offer = rtc::parse_offer(sdp, collections)?;
            offer.write_configuration(suite, stream_control, |part| {
                // SAFETY: the callback consumes the borrowed segment synchronously.
                unsafe { append(context, part.as_ptr(), part.len()) };
            })?;
            Ok((offer.audio, offer.data_mid))
        });
    match result {
        Ok((audio, data_mid)) => OfferResult {
            audio: Slice::bytes(audio),
            data_mid: data_mid.map_or_else(Slice::missing, Slice::bytes),
            status: 0,
        },
        Err(error) => OfferResult {
            audio: Slice::missing(),
            data_mid: Slice::missing(),
            status: code(Err(error)),
        },
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_rtc_answer(
    sdp: Slice,
    collections: bool,
    server: Slice,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: both inputs remain live throughout the call.
    let Some((sdp, server)) = (unsafe { sdp.view().zip(server.view()) }) else {
        return rtc::AnswerError::Configuration as u8;
    };
    let (Ok(offer), Some(append)) = (rtc::parse_offer(sdp, collections), append) else {
        return rtc::AnswerError::Configuration as u8;
    };
    rtc::write_answer(&offer, server, |part| {
        // SAFETY: the callback consumes each borrowed segment synchronously.
        unsafe { append(context, part.as_ptr(), part.len()) };
    })
    .map_or_else(|error| error as u8, |()| 0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_rtc_credential(input: Slice, minimum: usize) -> bool {
    // SAFETY: the caller lends the opaque string for this synchronous check.
    (unsafe { input.view() }).is_some_and(|input| rtc::remote_credential(input, minimum))
}

#[repr(C)]
pub struct VideoOfferResult {
    source: rtc::VideoSource,
    receiving_capacity: u8,
    status: u8,
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_rtc_video_offer(
    sdp: Slice,
    audio: *mut c_void,
    video: *mut c_void,
    append: Option<Append>,
) -> VideoOfferResult {
    // SAFETY: the caller lends the SDP for this call and consumes the two outputs synchronously.
    let result = (unsafe { sdp.view() })
        .ok_or(Error::Malformed)
        .and_then(|sdp| {
            let append = append.ok_or(Error::Malformed)?;
            let offer = rtc::parse_video_offer(sdp)?;
            offer.write_audio_sdp(|part| {
                // SAFETY: the segment stays live through the callback.
                unsafe { append(audio, part.as_ptr(), part.len()) };
            });
            offer.write_configuration(|part| {
                // SAFETY: the segment stays live through the callback.
                unsafe { append(video, part.as_ptr(), part.len()) };
            });
            Ok((offer.source, offer.receiving_capacity))
        });
    match result {
        Ok((source, receiving_capacity)) => VideoOfferResult {
            source,
            receiving_capacity,
            status: 0,
        },
        Err(error) => VideoOfferResult {
            source: rtc::VideoSource {
                primary: 0,
                retransmission: 0,
            },
            receiving_capacity: 0,
            status: code(Err(error)),
        },
    }
}

const MALFORMED_VIDEO: u8 = 7;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn kibble_meet_rtc_video_answer(
    sdp: Slice,
    audio: Slice,
    server: Slice,
    sources: *const rtc::VideoSource,
    count: usize,
    context: *mut c_void,
    append: Option<Append>,
) -> u8 {
    // SAFETY: the caller lends all inputs and consumes output segments synchronously.
    let (Some(sdp), Some(audio), Some(server), Some(append)) = (
        unsafe { sdp.view() },
        unsafe { audio.view() },
        unsafe { server.view() },
        append,
    ) else {
        return MALFORMED_VIDEO;
    };
    let sources = if count == 0 {
        &[]
    } else if count <= 8 && !sources.is_null() && sources.is_aligned() {
        // SAFETY: the caller lends count initialized records for this call.
        unsafe { core::slice::from_raw_parts(sources, count) }
    } else {
        return MALFORMED_VIDEO;
    };
    let (Ok(offer), Ok(audio)) = (rtc::parse_video_offer(sdp), rtc::parse_offer(audio, true))
    else {
        return MALFORMED_VIDEO;
    };
    rtc::write_video_answer(&offer, &audio, server, sources, |part| {
        // SAFETY: the segment stays live through the callback.
        unsafe { append(context, part.as_ptr(), part.len()) };
    })
    .map_or_else(
        |error| match error {
            rtc::VideoAnswerError::Audio(error) => error as u8,
            rtc::VideoAnswerError::Malformed => MALFORMED_VIDEO,
        },
        |()| 0,
    )
}

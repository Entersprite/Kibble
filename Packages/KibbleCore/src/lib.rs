#![no_std]
#![deny(unsafe_op_in_unsafe_fn)]

#[cfg(any(feature = "service-wire", feature = "provider-host"))]
extern crate std;

#[cfg(feature = "service")]
pub mod account_recovery;
#[cfg(feature = "service-ffi")]
mod account_recovery_ffi;
#[cfg(feature = "service")]
pub mod account_watch;
#[cfg(feature = "service-ffi")]
mod account_watch_ffi;
#[cfg(feature = "provider")]
pub mod api_wire;
#[cfg(feature = "provider-ffi")]
mod api_wire_ffi;
#[cfg(feature = "provider")]
pub mod channel;
#[cfg(feature = "provider-ffi")]
mod channel_ffi;
#[cfg(feature = "provider-host")]
pub mod channel_host;
#[cfg(feature = "provider-http")]
pub mod channel_http;
#[cfg(feature = "provider")]
pub mod channel_json;
#[cfg(feature = "provider-ffi")]
mod channel_json_ffi;
#[cfg(feature = "provider")]
pub mod channel_request;
#[cfg(feature = "provider-ffi")]
mod channel_request_ffi;
#[cfg(feature = "service")]
pub mod client_interests;
#[cfg(feature = "service-ffi")]
mod client_interests_ffi;
#[cfg(any(feature = "service-wire", feature = "provider-host"))]
mod decimal;
#[cfg(feature = "service")]
pub mod event_page;
#[cfg(feature = "service-ffi")]
mod event_page_ffi;
#[cfg(feature = "provider-ffi")]
mod ffi;
#[cfg(any(feature = "service", feature = "storage"))]
pub mod journal;
#[cfg(any(feature = "provider", feature = "service"))]
mod json;
#[cfg(feature = "service")]
mod json_write;
#[cfg(feature = "service")]
pub mod link;
#[cfg(feature = "service-ffi")]
mod link_ffi;
#[cfg(feature = "provider-ffi")]
mod meet_activity_ffi;
#[cfg(feature = "provider")]
pub mod meet_data;
#[cfg(feature = "provider-ffi")]
mod meet_data_ffi;
#[cfg(feature = "provider-ffi")]
mod meet_host_policy_ffi;
#[cfg(feature = "provider-ffi")]
mod meet_media_ffi;
#[cfg(feature = "provider-ffi")]
mod meet_rtc_ffi;
#[cfg(feature = "provider-ffi")]
mod meet_video_ffi;
#[cfg(any(feature = "service", feature = "storage"))]
pub mod operation;
#[cfg(feature = "service-host")]
mod pblite;
#[cfg(feature = "provider")]
pub mod protobuf;
#[cfg(feature = "service")]
pub mod provider_batch;
#[cfg(feature = "service")]
pub mod reduction;
#[cfg(feature = "service-ffi")]
mod reduction_ffi;
#[cfg(any(
    feature = "service-ffi",
    feature = "service-wire",
    all(test, feature = "service")
))]
mod reply_envelope;
#[cfg(feature = "service-ffi")]
mod reply_envelope_ffi;
#[cfg(feature = "service")]
pub mod request_envelope;
#[cfg(feature = "service-ffi")]
mod request_envelope_ffi;
#[cfg(feature = "service")]
pub mod runtime;
#[cfg(feature = "service-ffi")]
mod runtime_ffi;
#[cfg(feature = "service")]
pub mod service;
#[cfg(feature = "service-ffi")]
mod service_bytes_ffi;
#[cfg(feature = "service-ffi")]
mod service_ffi;
#[cfg(feature = "service-host-ffi")]
mod service_host_ffi;
#[cfg(feature = "service-wire")]
pub mod service_wire;
#[cfg(feature = "storage")]
pub mod storage;
#[cfg(feature = "storage-ffi")]
mod storage_ffi;
#[cfg(feature = "service")]
pub mod subscriptions;
#[cfg(feature = "service-ffi")]
mod subscriptions_ffi;
#[cfg(feature = "service")]
pub mod transfer;
#[cfg(feature = "service-ffi")]
mod transfer_ffi;
#[cfg(any(feature = "provider", feature = "service"))]
mod utf8;
#[cfg(feature = "provider")]
pub mod webchannel;
#[cfg(feature = "service")]
pub mod work;
#[cfg(feature = "service-ffi")]
mod work_ffi;

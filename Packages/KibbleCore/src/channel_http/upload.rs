use super::{CookieStore, GoogleRpc, RpcResponse, absorb, sensitive_header};
use crate::channel_request::percent_encode;
use futures_util::stream;
use reqwest::{
    Body, RequestBuilder, Response, Url,
    header::{CONTENT_LENGTH, COOKIE, LOCATION},
};
use std::{
    io,
    string::{String, ToString},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
    vec,
    vec::Vec,
};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
    sync::watch,
};
use unicode_normalization::UnicodeNormalization;

const START_TIMEOUT: Duration = Duration::from_secs(30);
const FINALIZE_TIMEOUT: Duration = Duration::from_secs(600);
const CHUNK_BYTES: usize = 64 * 1024;
const MAXIMUM_REPLY_BYTES: usize = 64 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UploadError {
    InvalidRequest,
    InvalidFile,
    Cancelled,
    Credentials,
    Transport,
    SignInRequired,
    StartRejected(u16),
    MissingAddress,
    RejectedAddress,
    FinalizeRejected(u16),
    BodyIncomplete,
    ReplyTooLarge,
}

pub(crate) struct UploadRequest<'a> {
    pub group: &'a str,
    pub name: &'a str,
    pub content_type: &'a str,
    pub length: u64,
    pub xsrf: Option<&'a str>,
}

pub(crate) struct PendingUpload(Url);

impl GoogleRpc {
    pub(crate) async fn start_upload(
        &self,
        request: UploadRequest<'_>,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<PendingUpload, UploadError> {
        let mut url = self
            .base
            .join("uploads")
            .map_err(|_| UploadError::InvalidRequest)?;
        let mut query = b"group_id=".to_vec();
        percent_encode(request.group.as_bytes(), &mut |bytes| {
            query.extend_from_slice(bytes)
        });
        url.set_query(Some(
            core::str::from_utf8(&query).expect("percent encoding produces ASCII"),
        ));
        let name: String = request
            .name
            .nfc()
            .map(|character| {
                if character < '\u{20}' || character == '\u{7f}' {
                    ' '
                } else {
                    character
                }
            })
            .collect();
        let request_builder = self
            .client
            .post(url.clone())
            .timeout(START_TIMEOUT)
            .header("x-goog-upload-protocol", "resumable")
            .header("x-goog-upload-command", "start")
            .header("x-goog-upload-content-length", request.length.to_string())
            .header("x-goog-upload-content-type", request.content_type)
            .header("x-goog-upload-file-name", name.as_bytes());
        let response =
            upload_exchange(request_builder, &url, cookies, request.xsrf, &mut shutdown).await?;
        if !response.status().is_success() {
            return Err(UploadError::StartRejected(response.status().as_u16()));
        }
        let address = response
            .headers()
            .get("x-goog-upload-url")
            .ok_or(UploadError::MissingAddress)?;
        let address = Url::parse(address.to_str().map_err(|_| UploadError::RejectedAddress)?)
            .map_err(|_| UploadError::RejectedAddress)?;
        if !trusted_upload(&self.base, &address) {
            return Err(UploadError::RejectedAddress);
        }
        Ok(PendingUpload(address))
    }

    pub(crate) async fn finalize_upload(
        &self,
        pending: PendingUpload,
        body: UploadBody,
        xsrf: Option<&str>,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        mut progress: impl FnMut(u64) + Send + 'static,
    ) -> Result<RpcResponse, UploadError> {
        let address = pending.0;
        if !trusted_upload(&self.base, &address) {
            return Err(UploadError::RejectedAddress);
        }
        let length = body.length;
        let provided = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&provided);
        let xsrf = xsrf.filter(|_| address.origin() == self.base.origin());
        let request = self
            .client
            .put(address.clone())
            .timeout(FINALIZE_TIMEOUT)
            .header("x-goog-upload-protocol", "resumable")
            .header("x-goog-upload-command", "upload, finalize")
            .header("x-goog-upload-offset", "0")
            .header(CONTENT_LENGTH, length.to_string())
            .body(body.stream(move |bytes| {
                counter.store(bytes, Ordering::Release);
                progress(bytes);
            }));
        let response = upload_exchange(request, &address, cookies, xsrf, &mut shutdown).await?;
        let status = response.status();
        if !status.is_success() {
            return Err(UploadError::FinalizeRejected(status.as_u16()));
        }
        if provided.load(Ordering::Acquire) != length {
            return Err(UploadError::BodyIncomplete);
        }
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Err(UploadError::Cancelled),
            result = upload_reply(response) => result,
        }
    }
}

pub(crate) struct UploadBody {
    file: File,
    length: u64,
}

impl UploadBody {
    pub(crate) async fn open(file: std::fs::File, length: u64) -> Result<Self, UploadError> {
        let mut file = File::from_std(file);
        let metadata = file
            .metadata()
            .await
            .map_err(|_| UploadError::InvalidFile)?;
        if !metadata.is_file() || metadata.len() != length {
            return Err(UploadError::InvalidFile);
        }
        file.seek(io::SeekFrom::Start(0))
            .await
            .map_err(|_| UploadError::InvalidFile)?;
        Ok(Self { file, length })
    }

    fn stream(self, progress: impl FnMut(u64) + Send + 'static) -> Body {
        if self.length == 0 {
            return Body::from(Vec::new());
        }
        Body::wrap_stream(stream::try_unfold(
            (self.file, 0, progress),
            move |(mut file, sent, mut progress)| async move {
                let count = (self.length - sent).min(CHUNK_BYTES as u64) as usize;
                if count == 0 {
                    return Ok(None);
                }
                let mut bytes = vec![0; count];
                let count = file.read(&mut bytes).await?;
                if count == 0 {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
                }
                bytes.truncate(count);
                let sent = sent + count as u64;
                progress(sent);
                Ok(Some((bytes, (file, sent, progress))))
            },
        ))
    }
}

fn trusted_upload(base: &Url, address: &Url) -> bool {
    if !address.username().is_empty()
        || address.password().is_some()
        || address.fragment().is_some()
    {
        return false;
    }
    if base.scheme() != "https" {
        // The public constructor only supplies HTTPS. Test servers may use
        // HTTP and cannot redirect the payload beyond their original origin.
        return address.origin() == base.origin();
    }
    address.scheme() == "https"
        && address.port().is_none()
        && address.host_str().is_some_and(|host| {
            Some(host) == base.host_str() || host == "google.com" || host.ends_with(".google.com")
        })
}

async fn upload_exchange(
    mut request: RequestBuilder,
    address: &Url,
    cookies: &mut impl CookieStore,
    xsrf: Option<&str>,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<Response, UploadError> {
    if *shutdown.borrow() || shutdown.has_changed().is_err() {
        return Err(UploadError::Cancelled);
    }
    let mut scope = address.clone();
    scope.set_query(None);
    if let Some(xsrf) = xsrf {
        request = request.header(
            "x-framework-xsrf-token",
            sensitive_header(xsrf).map_err(|_| UploadError::Credentials)?,
        );
    }
    let cookie = cookies
        .cookie_header(&scope)
        .map_err(|_| UploadError::Credentials)?;
    if let Some(cookie) = &cookie {
        request = request.header(
            COOKIE,
            sensitive_header(cookie).map_err(|_| UploadError::Credentials)?,
        );
    }
    let response = tokio::select! {
        biased;
        _ = shutdown.wait_for(|cancelled| *cancelled) => return Err(UploadError::Cancelled),
        response = request.send() => response.map_err(|_| UploadError::Transport)?,
    };
    if cookie.is_some() {
        absorb(cookies, &response).map_err(|_| UploadError::Credentials)?;
    }
    if response.status().is_redirection()
        && response
            .headers()
            .get(LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|location| address.join(location).ok())
            .is_some_and(|target| target.host_str() == Some("accounts.google.com"))
    {
        return Err(UploadError::SignInRequired);
    }
    Ok(response)
}

async fn upload_reply(mut response: Response) -> Result<RpcResponse, UploadError> {
    if response
        .content_length()
        .is_some_and(|size| size > MAXIMUM_REPLY_BYTES as u64)
    {
        return Err(UploadError::ReplyTooLarge);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UploadError::Transport)? {
        if chunk.len() > MAXIMUM_REPLY_BYTES - bytes.len() {
            return Err(UploadError::ReplyTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(RpcResponse {
        status: response.status().as_u16(),
        body: bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_destination_must_be_https_and_dots_must_delimit_the_google_domain() {
        let base = Url::parse("https://chat.google.com/u/2/").unwrap();
        for address in [
            "https://chat.google.com/u/2/upload/token",
            "https://upload.google.com/token",
            "https://google.com/token",
        ] {
            assert!(trusted_upload(&base, &Url::parse(address).unwrap()));
        }
        for address in [
            "http://chat.google.com/token",
            "https://evilgoogle.com/token",
            "https://google.com.other.test/token",
            "https://chat.google.com:4430/token",
            "https://name@chat.google.com/token",
            "https://chat.google.com/token#fragment",
        ] {
            assert!(!trusted_upload(&base, &Url::parse(address).unwrap()));
        }
    }
}

use super::{CookieStore, GoogleRpc, absorb, sensitive_header};
use crate::channel_request::percent_encode;
use reqwest::{
    Response, Url,
    header::{
        CONTENT_DISPOSITION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, COOKIE, LOCATION,
    },
};
use std::{
    fs::{self, OpenOptions},
    path::{Path, PathBuf},
    string::String,
    time::Duration,
};
use tokio::{fs::File, io::AsyncWriteExt, sync::watch};

const HOP_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HOPS: usize = 10;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AttachmentRendition {
    File,
    Preview,
    Original,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DownloadError {
    InvalidAddress,
    Credentials,
    Transport,
    Cancelled,
    SignInRequired,
    RedirectWithoutLocation,
    TooManyRedirects,
    Rejected(u16),
    HtmlInsteadOfAttachment,
    TooLarge,
    Truncated { expected: u64, received: u64 },
    Destination,
}

#[derive(Debug, Eq, PartialEq)]
pub struct DownloadedAttachment {
    pub byte_size: u64,
    pub content_type: Option<String>,
    pub content_disposition: Option<String>,
}

pub(crate) struct DownloadRequest<'a> {
    pub token: &'a str,
    pub content_type: &'a str,
    pub rendition: AttachmentRendition,
    pub byte_limit: u64,
    pub xsrf: Option<&'a str>,
    pub destination: &'a Path,
}

impl GoogleRpc {
    pub(crate) async fn download(
        &self,
        request: DownloadRequest<'_>,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        progress: impl FnMut(u64, Option<u64>),
    ) -> Result<CompletedDownload, DownloadError> {
        if *shutdown.borrow() || shutdown.has_changed().is_err() {
            return Err(DownloadError::Cancelled);
        }
        tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Err(DownloadError::Cancelled),
            result = self.fetch_file(request, cookies, progress) => result,
        }
    }

    async fn fetch_file(
        &self,
        request: DownloadRequest<'_>,
        cookies: &mut impl CookieStore,
        mut progress: impl FnMut(u64, Option<u64>),
    ) -> Result<CompletedDownload, DownloadError> {
        let mut url = attachment_url(&self.base, &request)?;
        for _ in 0..MAX_HOPS {
            if !permitted(&self.base, &url) {
                return Err(DownloadError::InvalidAddress);
            }
            let response = self.fetch_hop(&url, cookies, request.xsrf).await?;
            if response.status().is_redirection() {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|raw| raw.to_str().ok())
                    .ok_or(DownloadError::RedirectWithoutLocation)?;
                url = url
                    .join(location)
                    .map_err(|_| DownloadError::InvalidAddress)?;
                if url.host_str() == Some("accounts.google.com") {
                    return Err(DownloadError::SignInRequired);
                }
                continue;
            }
            if !response.status().is_success() {
                return Err(DownloadError::Rejected(response.status().as_u16()));
            }
            let content_type = header_string(&response, CONTENT_TYPE);
            let page_allowed =
                request.rendition == AttachmentRendition::File && is_html(request.content_type);
            if !page_allowed && content_type.as_deref().is_some_and(is_html) {
                return Err(DownloadError::HtmlInsteadOfAttachment);
            }
            let content_disposition = header_string(&response, CONTENT_DISPOSITION);
            let (file, byte_size) = write_response(
                response,
                request.destination,
                request.byte_limit,
                &mut progress,
            )
            .await?;
            return Ok(CompletedDownload {
                file,
                result: DownloadedAttachment {
                    byte_size,
                    content_type,
                    content_disposition,
                },
            });
        }
        Err(DownloadError::TooManyRedirects)
    }

    async fn fetch_hop(
        &self,
        url: &Url,
        cookies: &mut impl CookieStore,
        xsrf: Option<&str>,
    ) -> Result<Response, DownloadError> {
        let same_origin = url.origin() == self.base.origin();
        let mut request = self.client.get(url.clone()).timeout(HOP_TIMEOUT);
        if let Some(xsrf) = xsrf.filter(|_| same_origin) {
            request = request.header(
                "x-framework-xsrf-token",
                sensitive_header(xsrf).map_err(|_| DownloadError::Credentials)?,
            );
        }
        let cookie = if carries_cookies(&self.base, url) {
            let mut scope = url.clone();
            scope.set_query(None);
            cookies
                .cookie_header(&scope)
                .map_err(|_| DownloadError::Credentials)?
        } else {
            None
        };
        if let Some(cookie) = &cookie {
            request = request.header(
                COOKIE,
                sensitive_header(cookie).map_err(|_| DownloadError::Credentials)?,
            );
        }
        let response = request.send().await.map_err(|_| DownloadError::Transport)?;
        if cookie.is_some() {
            absorb(cookies, &response).map_err(|_| DownloadError::Credentials)?;
        }
        Ok(response)
    }
}

fn attachment_url(base: &Url, request: &DownloadRequest<'_>) -> Result<Url, DownloadError> {
    let mut url = base
        .join("api/get_attachment_url")
        .map_err(|_| DownloadError::InvalidAddress)?;
    let (kind, size) = match request.rendition {
        AttachmentRendition::File => ("DOWNLOAD_URL", None),
        AttachmentRendition::Preview => ("FIFE_URL", Some("w1024")),
        AttachmentRendition::Original => ("FIFE_URL", Some("w10000-h10000")),
    };
    let mut query = b"url_type=".to_vec();
    query.extend_from_slice(kind.as_bytes());
    query.extend_from_slice(b"&content_type=");
    percent_encode(request.content_type.as_bytes(), &mut |bytes| {
        query.extend_from_slice(bytes)
    });
    query.extend_from_slice(b"&attachment_token=");
    percent_encode(request.token.as_bytes(), &mut |bytes| {
        query.extend_from_slice(bytes)
    });
    if let Some(size) = size {
        query.extend_from_slice(b"&sz=");
        query.extend_from_slice(size.as_bytes());
    }
    url.set_query(Some(
        core::str::from_utf8(&query).expect("percent encoding produces ASCII"),
    ));
    Ok(url)
}

fn domain(url: &Url, base: &str) -> bool {
    url.host_str().is_some_and(|host| {
        host == base
            || host
                .strip_suffix(base)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn carries_cookies(base: &Url, url: &Url) -> bool {
    url.origin() == base.origin() || (url.scheme() == "https" && domain(url, "google.com"))
}

fn permitted(base: &Url, url: &Url) -> bool {
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return false;
    }
    #[cfg(test)]
    if base.scheme() == "http"
        && url.scheme() == "http"
        && base.host_str() == Some("127.0.0.1")
        && url.host_str() == base.host_str()
    {
        return true;
    }
    url.scheme() == "https"
        && url.port().is_none()
        && (carries_cookies(base, url)
            || ["googleusercontent.com", "gstatic.com", "googleapis.com"]
                .iter()
                .any(|suffix| domain(url, suffix)))
}

fn header_string(response: &Response, name: reqwest::header::HeaderName) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(String::from)
}

fn is_html(content_type: &str) -> bool {
    content_type
        .get(.."text/html".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("text/html"))
}

async fn write_response(
    mut response: Response,
    destination: &Path,
    byte_limit: u64,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<(OwnedDestination, u64), DownloadError> {
    let expected = response
        .headers()
        .get(CONTENT_ENCODING)
        .is_none_or(|encoding| encoding.as_bytes().eq_ignore_ascii_case(b"identity"))
        .then(|| {
            response
                .headers()
                .get(CONTENT_LENGTH)?
                .to_str()
                .ok()?
                .parse::<u64>()
                .ok()
        })
        .flatten();
    if expected.is_some_and(|total| total > byte_limit) {
        return Err(DownloadError::TooLarge);
    }
    let (spool, mut file) = OwnedDestination::create(destination)?;
    let mut received = 0;
    loop {
        let chunk = response.chunk().await.map_err(|_| {
            expected
                .filter(|&total| received < total)
                .map_or(DownloadError::Transport, |expected| {
                    DownloadError::Truncated { expected, received }
                })
        })?;
        let Some(chunk) = chunk else {
            break;
        };
        if chunk.len() as u64 > byte_limit - received {
            return Err(DownloadError::TooLarge);
        }
        file.write_all(&chunk)
            .await
            .map_err(|_| DownloadError::Destination)?;
        received += chunk.len() as u64;
        progress(received, expected);
    }
    if let Some(expected) = expected.filter(|&size| size != received) {
        return Err(DownloadError::Truncated { expected, received });
    }
    file.flush().await.map_err(|_| DownloadError::Destination)?;
    Ok((spool, received))
}

struct OwnedDestination {
    path: PathBuf,
    committed: bool,
}

impl OwnedDestination {
    fn create(destination: &Path) -> Result<(Self, File), DownloadError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(destination)
            .map_err(|_| DownloadError::Destination)?;
        Ok((
            Self {
                path: destination.into(),
                committed: false,
            },
            File::from_std(file),
        ))
    }
}

impl Drop for OwnedDestination {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

pub(crate) struct CompletedDownload {
    file: OwnedDestination,
    result: DownloadedAttachment,
}

impl CompletedDownload {
    pub(crate) fn byte_size(&self) -> u64 {
        self.result.byte_size
    }

    pub(crate) fn commit(mut self) -> DownloadedAttachment {
        self.file.committed = true;
        self.result
    }
}

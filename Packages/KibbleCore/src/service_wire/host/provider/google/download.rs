use super::{GoogleLiveError, GoogleLiveSession};
use crate::{
    channel_http::{
        AttachmentRendition, CookieStore, DownloadError, DownloadedAttachment, GoogleRpc,
        download::{CompletedDownload, DownloadRequest},
    },
    service_wire::{encode, host::DownloadDispatch},
    storage::{ColumnValue, Error, MediaOrigin, MediaProjection, ProjectionRow, Storage},
};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::{path::Path, string::String, vec::Vec};
use tokio::sync::watch;

const FILE_LIMIT: u64 = 128 * 1024 * 1024;
const IMAGE_LIMIT: u64 = 10 * 1024 * 1024;
const MEDIA_KEY_LIMIT: usize = 32 * 1024;

/// A catalog selector and a private spool path reserved by the transfer owner.
/// Only the trusted host supplies the destination. The path must be absent.
pub struct GoogleAttachmentDownload<'a> {
    pub id: &'a str,
    pub rendition: AttachmentRendition,
    pub maximum_bytes: u64,
    pub destination: &'a Path,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoogleDownloadError {
    InvalidRequest,
    NotAuthorized,
    Session(GoogleLiveError),
    Transfer(DownloadError),
    Storage(Error),
}

impl From<GoogleLiveError> for GoogleDownloadError {
    fn from(error: GoogleLiveError) -> Self {
        Self::Session(error)
    }
}

impl From<DownloadError> for GoogleDownloadError {
    fn from(error: DownloadError) -> Self {
        Self::Transfer(error)
    }
}

impl From<Error> for GoogleDownloadError {
    fn from(error: Error) -> Self {
        Self::Storage(error)
    }
}

impl GoogleLiveSession<'_> {
    /// Drive the effect issued by the serialized begin request. A later
    /// control request reads its status and binary requests read its spool.
    pub async fn run_download(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        mut shutdown: watch::Receiver<bool>,
        job: DownloadDispatch,
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<(), GoogleLiveError> {
        if !self.host()?.allow_download(self.provider, &job, clock()) {
            return Ok(());
        }
        let request = GoogleAttachmentDownload {
            id: &job.selector,
            rendition: job.rendition,
            maximum_bytes: job.maximum,
            destination: &job.spool.file,
        };
        let result = tokio::select! {
            biased;
            _ = shutdown.wait_for(|cancelled| *cancelled) => Err(DownloadError::Cancelled),
            result = job.grant.fetch(api, self.xsrf_token, cookies, job.shutdown.clone(), &request, |_, _| {}) => result,
        };
        let mut host = self.host()?;
        host.finish_download(self.provider, &job, result, clock());
        drop(job);
        let _ = host.reap_transfers(clock());
        Ok(())
    }

    /// Publishes the completed spool file only while its catalog source and
    /// provider generation are still current.
    pub async fn download_attachment(
        &self,
        api: &GoogleRpc,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        request: GoogleAttachmentDownload<'_>,
        progress: impl FnMut(u64, Option<u64>),
        mut clock: impl FnMut() -> DateTime<Utc>,
    ) -> Result<DownloadedAttachment, GoogleDownloadError> {
        let now = super::super::seconds(clock());
        let source = {
            let mut host = self.host()?;
            let (_, binding) = host
                .provider_binding(self.provider)
                .map_err(GoogleLiveError::from)?;
            binding
                .database
                .read(|storage| AttachmentGrant::resolve(storage, request.id, now))
                .map_err(invalid_grant)?
                .ok_or(GoogleDownloadError::NotAuthorized)?
        };

        let completed = source
            .fetch(
                api,
                self.xsrf_token,
                cookies,
                shutdown.clone(),
                &request,
                progress,
            )
            .await?;

        let now = super::super::seconds(clock());
        let mut host = self.host()?;
        let (_, binding) = host
            .provider_binding(self.provider)
            .map_err(GoogleLiveError::from)?;
        if !binding
            .database
            .read(|storage| source.current(storage, now))?
        {
            return Err(GoogleDownloadError::NotAuthorized);
        }
        if *shutdown.borrow() || shutdown.has_changed().is_err() {
            return Err(DownloadError::Cancelled.into());
        }
        Ok(completed.commit())
    }
}

pub(in crate::service_wire::host) fn attachment_limit(rendition: AttachmentRendition) -> u64 {
    match rendition {
        AttachmentRendition::File => FILE_LIMIT,
        AttachmentRendition::Preview | AttachmentRendition::Original => IMAGE_LIMIT,
    }
}

fn invalid_grant(error: Error) -> GoogleDownloadError {
    match error {
        Error::Invalid => GoogleDownloadError::InvalidRequest,
        error => error.into(),
    }
}

pub(in crate::service_wire::host) struct AttachmentGrant {
    key: Vec<u8>,
    source: AttachmentSource,
}

impl AttachmentGrant {
    pub(in crate::service_wire::host) fn resolve(
        storage: &Storage<'_>,
        token: &str,
        now: f64,
    ) -> Result<Option<Self>, Error> {
        if token.is_empty() || token.len() > MEDIA_KEY_LIMIT {
            return Err(Error::Invalid);
        }
        let key = encode(&json!({"type": "attachment", "id": token})).map_err(|_| Error::Codec)?;
        if key.len() > MEDIA_KEY_LIMIT {
            return Err(Error::Invalid);
        }
        let mut source = None;
        storage.read_media(MediaProjection::VisibleSources { key: &key, now }, |row| {
            if source.is_none() {
                source = Some(AttachmentSource::read(row, token)?);
            }
            Ok(())
        })?;
        Ok(source.map(|source| Self { key, source }))
    }

    pub(in crate::service_wire::host) fn current(
        &self,
        storage: &Storage<'_>,
        now: f64,
    ) -> Result<bool, Error> {
        storage.is_current_media_source(&self.key, &self.source.origin(), &self.source.version, now)
    }

    pub(in crate::service_wire::host) async fn fetch(
        &self,
        api: &GoogleRpc,
        xsrf: Option<&str>,
        cookies: &mut impl CookieStore,
        shutdown: watch::Receiver<bool>,
        request: &GoogleAttachmentDownload<'_>,
        progress: impl FnMut(u64, Option<u64>),
    ) -> Result<CompletedDownload, DownloadError> {
        api.download(
            DownloadRequest {
                token: request.id,
                content_type: &self.source.content_type,
                rendition: request.rendition,
                byte_limit: request
                    .maximum_bytes
                    .min(attachment_limit(request.rendition)),
                xsrf,
                destination: request.destination,
            },
            cookies,
            shutdown,
            progress,
        )
        .await
    }
}

#[derive(Default)]
struct AttachmentSource {
    pinned: bool,
    id: Vec<u8>,
    conversation: Vec<u8>,
    version: Vec<u8>,
    content_type: String,
}

impl AttachmentSource {
    fn read(mut row: ProjectionRow<'_>, token: &str) -> Result<Self, Error> {
        let mut source = Self::default();
        row.visit(|name, value| {
            match (name, value) {
                (b"originKind", ColumnValue::Text(b"message")) => {}
                (b"originKind", ColumnValue::Text(b"pinMessage")) => source.pinned = true,
                (b"originID", ColumnValue::Text(id)) => source.id = id.into(),
                (b"conversationID", ColumnValue::Text(id)) => source.conversation = id.into(),
                (b"version", ColumnValue::Text(version)) => source.version = version.into(),
                (b"value", ColumnValue::Blob(value)) => {
                    let attachment: Value =
                        serde_json::from_slice(value).map_err(|_| Error::Codec)?;
                    if attachment["id"].as_str() != Some(token) {
                        return Err(Error::Codec);
                    }
                    source.content_type = attachment["contentType"]
                        .as_str()
                        .ok_or(Error::Codec)?
                        .into();
                }
                (b"originKind" | b"originID" | b"conversationID" | b"version" | b"value", _) => {
                    return Err(Error::Codec);
                }
                _ => {}
            }
            Ok(())
        })?;
        Ok(source)
    }

    fn origin(&self) -> MediaOrigin<'_> {
        if self.pinned {
            MediaOrigin::PinnedMessage {
                conversation: &self.conversation,
                id: &self.id,
            }
        } else {
            MediaOrigin::Message {
                conversation: &self.conversation,
                id: &self.id,
            }
        }
    }
}

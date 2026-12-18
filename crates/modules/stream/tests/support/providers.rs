//! Minimal in-memory `Providers` test double for stream-cache integration tests.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use timbre_kernel::entity::{AccountView, EntityRef, ProviderId};
use timbre_kernel::http::Chunks;
use timbre_kernel::identity::UserName;
use timbre_kernel::media::{AssetValidator, ByteSpan};
use timbre_kernel::page::{Page, PageRequest};
use timbre_kernel::providers::{
    ByteSource, ClientDrmSession, CollectionKind, FormatPref, LinkCompletion, LinkStart, Opened,
    ProviderItem, ProviderSearchPage, ProviderStatus, Providers, SearchQuery, SourceMeta,
    StreamHead,
};
use timbre_kernel::{BoxFuture, Ctx, Failure, FailureCode, Fallible, Port};

pub(crate) const FAKE_DOWN_CODE: FailureCode = FailureCode::new("test.provider_down");

#[derive(Debug)]
struct ProviderDown;

impl ProviderDown {
    fn err<T>() -> Fallible<T> {
        Err(Box::new(Self))
    }
}

impl Failure for ProviderDown {
    fn code(&self) -> FailureCode {
        FAKE_DOWN_CODE
    }
    fn status(&self) -> u16 {
        503
    }
    fn public_message(&self) -> &'static str {
        "upstream provider is offline"
    }
}

struct VecChunks {
    data: Vec<u8>,
    pos: usize,
    chunk_size: usize,
}

impl Chunks for VecChunks {
    fn poll_chunk(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<Option<Fallible<Vec<u8>>>> {
        if self.pos >= self.data.len() {
            return Poll::Ready(None);
        }
        let end = (self.pos + self.chunk_size).min(self.data.len());
        let slice = self.data.get(self.pos..end).unwrap().to_vec();
        self.pos = end;
        Poll::Ready(Some(Ok(slice)))
    }
}

struct FakeByteSource {
    meta: SourceMeta,
    payload: Arc<Vec<u8>>,
}

impl ByteSource for FakeByteSource {
    fn meta(&self) -> &SourceMeta {
        &self.meta
    }

    fn read(
        &self,
        _ctx: &Ctx,
        span: ByteSpan,
    ) -> BoxFuture<Fallible<Pin<Box<dyn Chunks + Send + Sync>>>> {
        let start = usize::try_from(span.start()).unwrap();
        let end = usize::try_from(span.end()).unwrap();
        let slice = self.payload.get(start..=end).unwrap().to_vec();
        Box::pin(async move {
            let chunks: Pin<Box<dyn Chunks + Send + Sync>> = Box::pin(VecChunks {
                data: slice,
                pos: 0,
                chunk_size: 4096,
            });
            Ok(chunks)
        })
    }
}

pub(crate) struct FakeRemoteProviders {
    payload: Arc<Vec<u8>>,
    pub(crate) offline: AtomicBool,
    pub(crate) open_calls: AtomicUsize,
    pub(crate) probe_calls: AtomicUsize,
}

impl Port for FakeRemoteProviders {}

impl FakeRemoteProviders {
    pub(crate) fn new(payload: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            payload: Arc::new(payload),
            offline: AtomicBool::new(false),
            open_calls: AtomicUsize::new(0),
            probe_calls: AtomicUsize::new(0),
        })
    }

    fn source_meta(&self) -> SourceMeta {
        SourceMeta {
            size: u64::try_from(self.payload.len()).unwrap(),
            container: "webm".to_owned(),
            codec: "opus".to_owned(),
            mime: "audio/webm".to_owned(),
            validator: AssetValidator::from_bytes(b"test-validator-v1"),
            format_id: "opus-128".to_owned(),
            bitrate_kbps: Some(128),
            sample_rate: Some(48_000),
            channels: Some(2),
            bit_depth: None,
            duration: Duration::from_secs(180),
        }
    }
}

impl Providers for FakeRemoteProviders {
    fn status(&self, _: &Ctx, _: &UserName) -> BoxFuture<Fallible<Vec<ProviderStatus>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn begin_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: Option<&str>,
        _: Option<&str>,
    ) -> BoxFuture<Fallible<LinkStart>> {
        Box::pin(async { ProviderDown::err() })
    }
    fn complete_link(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: LinkCompletion,
    ) -> BoxFuture<Fallible<ProviderStatus>> {
        Box::pin(async { ProviderDown::err() })
    }
    fn unlink(&self, _: &Ctx, _: &UserName, _: &ProviderId) -> BoxFuture<Fallible> {
        Box::pin(async { Ok(()) })
    }
    fn search(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: SearchQuery,
        _: usize,
        _: usize,
    ) -> BoxFuture<Fallible<ProviderSearchPage>> {
        Box::pin(async { ProviderDown::err() })
    }
    fn fetch(
        &self,
        _: &Ctx,
        _: &UserName,
        _: Vec<EntityRef>,
    ) -> BoxFuture<Fallible<Vec<ProviderItem>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn collections(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: CollectionKind,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        Box::pin(async { ProviderDown::err() })
    }
    fn collection_items(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: PageRequest<'_>,
    ) -> BoxFuture<Fallible<Page<ProviderItem>>> {
        Box::pin(async { ProviderDown::err() })
    }
    fn probe_head(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
    ) -> BoxFuture<Fallible<StreamHead>> {
        self.probe_calls.fetch_add(1, Ordering::Relaxed);
        if self.offline.load(Ordering::Relaxed) {
            return Box::pin(async { ProviderDown::err() });
        }
        let meta = self.source_meta();
        Box::pin(async move { Ok(StreamHead::Bytes(meta)) })
    }
    fn open(
        &self,
        _: &Ctx,
        _: &UserName,
        _: EntityRef,
        _: Vec<FormatPref>,
        _: Duration,
    ) -> BoxFuture<Fallible<Opened>> {
        self.open_calls.fetch_add(1, Ordering::Relaxed);
        if self.offline.load(Ordering::Relaxed) {
            return Box::pin(async { ProviderDown::err() });
        }
        let meta = self.source_meta();
        let payload = Arc::clone(&self.payload);
        Box::pin(async move { Ok(Opened::Bytes(Box::new(FakeByteSource { meta, payload }))) })
    }
    fn account_view(&self, _: &UserName) -> AccountView {
        AccountView::default()
    }
    fn cached_snapshot(&self, _: &UserName, _: &EntityRef) -> Option<ProviderItem> {
        None
    }
    fn client_drm_session(
        &self,
        _: &Ctx,
        _: &UserName,
        _: &ProviderId,
        _: &str,
    ) -> BoxFuture<Fallible<ClientDrmSession>> {
        Box::pin(async { ProviderDown::err() })
    }
}

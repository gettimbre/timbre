#![expect(
    clippy::unwrap_used,
    reason = "test harness failures must fail the test"
)]

use super::Fixture;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use timbre_edge_config::Config;
use timbre_edge_coverart::ResolverConfig;
use timbre_edge_image::{Limits, decode, encode_jpeg};
use timbre_edge_sqlite::SharedDatabase;
use timbre_kernel::artwork::{Image, ImageBody};
use timbre_kernel::entities::Entities;
use timbre_kernel::entity::ArtHash;
use timbre_kernel::providers::RemoteArtwork;
use timbre_kernel::testing::Shared;
use timbre_kernel::{
    BoxFuture, Ctx, Fallible, LogFilter, Logger, Port, Registry, Resources, ThreadRuntime,
};
use timbre_library::CoverArtOverride;

struct FakeEntities {
    linked_track_id: String,
    art_id: String,
}
impl Port for FakeEntities {}
impl Entities for FakeEntities {
    fn resolve_stored(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: timbre_kernel::entity::EntityKind,
        _: &[&str],
    ) -> Fallible<Vec<timbre_kernel::entity::Resolved>> {
        Ok(Vec::new())
    }
    fn sync_since(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: timbre_kernel::SyncCursor,
        _: usize,
    ) -> Fallible<timbre_kernel::entity::EntitySyncPage> {
        unreachable!()
    }
    fn materialize(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: Vec<timbre_kernel::entity::EntityRef>,
        _: timbre_kernel::entity::Retention,
    ) -> BoxFuture<Fallible<Vec<String>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    fn upsert_source_link(
        &self,
        _: &Ctx,
        _: &timbre_kernel::entities::SourceLinkUpsert<'_>,
    ) -> Fallible {
        Ok(())
    }
    fn record_alias(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: &str,
        _: &str,
    ) -> Fallible {
        Ok(())
    }
    fn remove_alias(&self, _: &Ctx, _: &timbre_kernel::identity::UserName, _: &str) -> Fallible {
        Ok(())
    }
    fn local_source(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: &str,
    ) -> Fallible<Option<String>> {
        Ok(None)
    }
    fn set_local_link(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: &str,
        _: &str,
        _: timbre_kernel::entities::LinkOverride,
    ) -> Fallible {
        Ok(())
    }
    fn archive(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: &str,
    ) -> BoxFuture<Fallible<timbre_kernel::entities::Archived>> {
        unreachable!()
    }
    fn record_availability_check(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        _: &str,
        _: bool,
        _: Option<timbre_kernel::entity::Unavailability>,
    ) -> Fallible {
        Ok(())
    }
    fn linked_art_id(
        &self,
        _: &Ctx,
        _: &timbre_kernel::identity::UserName,
        local_track_id: &str,
    ) -> Fallible<Option<String>> {
        Ok((local_track_id == self.linked_track_id).then(|| self.art_id.clone()))
    }
}

struct FakeRemoteArt {
    bytes: Vec<u8>,
    hits: Arc<AtomicUsize>,
}
impl Port for FakeRemoteArt {}
impl RemoteArtwork for FakeRemoteArt {
    fn image(&self, _: &Ctx, _: &ArtHash, _: Option<u32>) -> BoxFuture<Fallible<Image>> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        let bytes = self.bytes.clone();
        Box::pin(async move {
            Ok(Image {
                body: ImageBody::Bytes(bytes),
                mime: "image/jpeg".to_owned(),
                etag: "0123456789abcdef0123456789abcdef".to_owned(),
            })
        })
    }
}

/// Generate a valid JPEG of dimensions `w x h` using only std + `timbre_edge_image`.
pub(crate) fn make_solid_jpeg(w: u32, h: u32, rgb: [u8; 3]) -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in data {
            crc ^= u32::from(b);
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    fn push_chunk(out: &mut Vec<u8>, kind: [u8; 4], data: &[u8]) {
        out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
        out.extend_from_slice(&kind);
        out.extend_from_slice(data);
        let mut body = Vec::with_capacity(4 + data.len());
        body.extend_from_slice(&kind);
        body.extend_from_slice(data);
        out.extend_from_slice(&crc32(&body).to_be_bytes());
    }
    let width = usize::try_from(w).unwrap();
    let height = usize::try_from(h).unwrap();
    let mut row = Vec::with_capacity(1 + width * 3);
    row.push(0);
    for _ in 0..width {
        row.extend_from_slice(&rgb);
    }
    let mut raw = Vec::with_capacity(height * row.len());
    for _ in 0..height {
        raw.extend_from_slice(&row);
    }
    let mut adler_a = 1_u32;
    let mut adler_b = 0_u32;
    for &b in &raw {
        adler_a = (adler_a + u32::from(b)) % 65521;
        adler_b = (adler_b + adler_a) % 65521;
    }
    let mut zlib = vec![0x78, 0x01];
    for chunk in raw.chunks(65_535) {
        let is_last = usize::from(chunk.len() < 65_535);
        zlib.push(u8::try_from(is_last).unwrap());
        let len = u16::try_from(chunk.len()).unwrap();
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    if raw.len().is_multiple_of(65_535) {
        zlib.extend_from_slice(&[1, 0, 0, 0xFF, 0xFF]);
    }
    zlib.extend_from_slice(&((adler_b << 16) | adler_a).to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 2, 0, 0, 0]);
    push_chunk(&mut png, *b"IHDR", &ihdr);
    push_chunk(&mut png, *b"IDAT", &zlib);
    push_chunk(&mut png, *b"IEND", &[]);
    let decoded = decode(
        &png,
        Limits {
            max_dimension: 8192,
            max_bytes: 10 * 1024 * 1024,
        },
    )
    .unwrap();
    encode_jpeg(&decoded).unwrap()
}

pub(crate) struct StubHttp {
    pub(crate) port: u16,
    pub(crate) hits: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl StubHttp {
    pub(crate) fn start(cover_a: Vec<u8>, cover_b: Vec<u8>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let hits_bg = Arc::clone(&hits);
        let stop_bg = Arc::clone(&stop);

        std::thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mut buf = [0_u8; 4096];
                        let Ok(n) = stream.read(&mut buf) else {
                            continue;
                        };
                        let line = String::from_utf8_lossy(buf.get(..n).unwrap_or_default());
                        let target = line
                            .lines()
                            .next()
                            .and_then(|l| l.split_whitespace().nth(1))
                            .unwrap_or("/");
                        hits_bg.fetch_add(1, Ordering::SeqCst);
                        let (status, ctype, body) = route_stub(target, port, &cover_a, &cover_b);
                        let head = format!(
                            "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes());
                        let _ = stream.write_all(&body);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self { port, hits, stop }
    }
}

fn route_stub(
    target: &str,
    port: u16,
    cover_a: &[u8],
    cover_b: &[u8],
) -> (u16, &'static str, Vec<u8>) {
    if target.starts_with("/itunes/search") && target.contains("Honeymoon") {
        (
            200,
            "application/json",
            format!(
                r#"{{"results":[{{"artistName":"Beach Bunny","collectionName":"Honeymoon","artworkUrl100":"http://127.0.0.1:{port}/img/a-100x100bb.jpg"}}]}}"#
            )
            .into_bytes(),
        )
    } else if target.starts_with("/itunes/search") && target.contains("Sugar") {
        (
            200,
            "application/json",
            format!(
                r#"{{"results":[{{"artistName":"Serani Poji","trackName":"Sugar Boo","artworkUrl100":"http://127.0.0.1:{port}/img/b-100x100bb.jpg"}}]}}"#
            )
            .into_bytes(),
        )
    } else if target == "/img/a-600x600bb.jpg" {
        (200, "image/jpeg", cover_a.to_vec())
    } else if target == "/img/b-600x600bb.jpg" {
        (200, "image/jpeg", cover_b.to_vec())
    } else {
        (
            200,
            "application/json",
            br#"{"results":[],"data":[],"release-groups":[],"recordings":[]}"#.to_vec(),
        )
    }
}

impl Drop for StubHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn build_ctx(
    fixture: &Fixture,
    port: u16,
    linked: Option<(String, Vec<u8>, Arc<AtomicUsize>)>,
) -> (Ctx, Shared) {
    build_ctx_with(fixture, port, linked, |reg, res| (reg, res))
}

pub(crate) fn build_ctx_with(
    fixture: &Fixture,
    port: u16,
    linked: Option<(String, Vec<u8>, Arc<AtomicUsize>)>,
    extra: impl FnOnce(Registry, Resources) -> (Registry, Resources),
) -> (Ctx, Shared) {
    let config_path = fixture.data("enrich-config.toml");
    let config_text = format!(
        "[library]\nroots = ['{}']\nscan_workers = 2\nwatch = false\nscan_on_start = false\nenrich_cover_art = true\nenrich_negative_ttl_secs = 3600\n",
        fixture.path("").display()
    );
    std::fs::write(&config_path, config_text).unwrap();
    let output = Shared::default();
    let resources = Resources::new()
        .with(Arc::new(Config::load(Some(&config_path)).unwrap()))
        .unwrap()
        .with(Arc::new(SharedDatabase::new(
            fixture.data("timbre.db"),
            |_, path| {
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                Ok(())
            },
        )))
        .unwrap()
        .with(Arc::new(CoverArtOverride(ResolverConfig::loopback(port))))
        .unwrap()
        .with(Arc::new(timbre_kernel::command::Output::new(Box::new(
            output.clone(),
        ))))
        .unwrap();

    let reg = Registry::new()
        .module("library", timbre_library::register)
        .unwrap();
    let (mut reg, resources) = extra(reg, resources);
    if let Some((tid, bytes, remote_hits)) = linked {
        reg.provide::<dyn Entities>(Arc::new(FakeEntities {
            linked_track_id: tid,
            art_id: "pa~0123456789abcdef0123456789abcdef".to_owned(),
        }))
        .unwrap();
        reg.provide::<dyn RemoteArtwork>(Arc::new(FakeRemoteArt {
            bytes,
            hits: remote_hits,
        }))
        .unwrap();
    }
    let kernel = reg.finish_with_resources(
        Logger::stdout(LogFilter::default()),
        Arc::new(ThreadRuntime::new()),
        resources,
    );
    kernel.check_config().unwrap();
    (Ctx::root(&kernel).for_cli(), output)
}

//! The cache Protocols share between fetches, and the hashes that pin what it holds.

use super::*;

/// The single object a cache rooted at `root` holds. Reached through the
/// filesystem rather than through the cache's own accessors, because a test that
/// corrupts an entry has to reach it the way rot would.
#[cfg(feature = "http-fetch")]
fn sole_object(root: &Path) -> PathBuf {
    let mut objects: Vec<_> = std::fs::read_dir(root.join("objects"))
        .expect("the cache filed an object")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(objects.len(), 1, "{:?}", objects);
    objects.pop().unwrap()
}

/// The single locator a cache rooted at `root` holds, and the record inside it.
/// Read through the filesystem rather than through [`FetchCache::lookup`], because
/// the question is which URL the store was filed under — not whether a URL the test
/// already has in hand is present.
#[cfg(feature = "http-fetch")]
fn sole_locator(root: &Path) -> (PathBuf, crate::ingress_meta::FetchMeta) {
    let mut locators: Vec<_> = std::fs::read_dir(root.join("urls"))
        .expect("the cache filed a locator")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(locators.len(), 1, "{:?}", locators);
    let path = locators.pop().unwrap();
    let record = std::fs::read_to_string(&path).unwrap();
    (path, serde_yaml::from_str(&record).unwrap())
}

/// A Protocol already holding `bytes`, beside a sidecar describing them as what
/// `url` served. Every field of a `<out>.arcmeta` is a field of a file inside the
/// Protocol, so `url` is as authored as `sha256` is.
#[cfg(feature = "http-fetch")]
fn protocol_claiming(dir: &Path, url: &str, bytes: &[u8]) {
    let out = artifact(dir);
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, bytes).unwrap();
    crate::ingress_meta::write(
        &out,
        &crate::ingress_meta::FetchMeta {
            url: url.to_string(),
            etag: Some(OPAQUE.to_string()),
            sha256: crate::state::content_hash(bytes),
            ..Default::default()
        },
    )
    .unwrap();
}

/// Two Protocols agree: same artifact bytes, and the same content identity beside
/// them. `fetched_unix` is a wall clock — no two runs share one — so it is
/// compared for presence, and every other field for value.
#[cfg(feature = "http-fetch")]
fn assert_same_result(left: &Path, right: &Path) {
    let (a, b) = (artifact(left), artifact(right));
    assert_eq!(
        std::fs::read(&a).unwrap(),
        std::fs::read(&b).unwrap(),
        "artifact bytes differ between {} and {}",
        left.display(),
        right.display()
    );
    let (ma, mb) = (
        crate::ingress_meta::read(&a).expect("sidecar written"),
        crate::ingress_meta::read(&b).expect("sidecar written"),
    );
    assert_eq!(ma.url, mb.url);
    assert_eq!(ma.request_headers, mb.request_headers);
    assert_eq!(ma.etag, mb.etag);
    assert_eq!(ma.last_modified, mb.last_modified);
    assert_eq!(ma.sha256, mb.sha256);
    assert_eq!(ma.content_sha256, mb.content_sha256);
    assert!(ma.fetched_unix.is_some() && mb.fetched_unix.is_some());
}

// The whole point, in one test: two Protocols name the same URL and the payload
// crosses the wire once. The second still asks the origin — it asks with a validator, so
// the answer is `304` and the bytes come off the shared store.
#[cfg(feature = "http-fetch")]
#[test]
fn two_protocols_fetching_the_same_url_transfer_it_once() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();

    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len(),
        "the first Protocol transfers the artifact"
    );

    fetch_with(second.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len(),
        "the second Protocol transferred it again"
    );
    assert_eq!(
        std::fs::read(artifact(second.path())).unwrap(),
        origin::PAYLOAD
    );
    assert_same_result(first.path(), second.path());
}

// The same, through the origin that declares a content hash and ignores
// conditional requests: the declaration is checked against what the shared store
// holds, so the body is never read even though the response is a `200`.
#[cfg(feature = "http-fetch")]
#[test]
fn a_declared_content_hash_the_cache_already_holds_transfers_nothing() {
    let digest = payload_digest();
    let server =
        origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();

    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();

    assert_eq!(server.bytes_served(), origin::PAYLOAD.len());
    assert_eq!(server.hits("/blob"), 1, "the payload host was asked twice");
    assert_same_result(first.path(), second.path());
}

// Parity, demonstrated: the same two Protocols against the same origin, once with
// no cache and once with one. The cached pair transfers the payload once and the
// uncached pair twice — and all four Protocols end holding the same artifact and
// the same content identity.
#[cfg(feature = "http-fetch")]
#[test]
fn a_cached_run_and_an_uncached_run_agree() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let uncached = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    for dir in &uncached {
        fetch_with(dir.path(), &url, None, "").unwrap();
    }
    let without = server.bytes_served();
    assert_eq!(
        without,
        origin::PAYLOAD.len() * 2,
        "without a cache each Protocol transfers the artifact"
    );

    let (_store, cache) = shared_cache();
    let cached = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    for dir in &cached {
        fetch_with(dir.path(), &url, Some(&cache), "").unwrap();
    }
    assert_eq!(
        server.bytes_served() - without,
        origin::PAYLOAD.len(),
        "with one, the pair transfers it once"
    );

    for dir in [&uncached[1], &cached[0], &cached[1]] {
        assert_same_result(uncached[0].path(), dir.path());
    }
}

// The cache does not decide freshness. A hit is put to the origin, which is what
// keeps a cached run agreeing with an uncached one when the remote has moved —
// and the exception is a manifest that pinned the hash, which named the bytes and
// leaves the origin nothing to add.
#[cfg(feature = "http-fetch")]
#[test]
fn a_cache_hit_is_revalidated_unless_the_manifest_pinned_the_hash() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let first = tempfile::tempdir().unwrap();
    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    let asked = server.hits("/file");

    let second = tempfile::tempdir().unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.hits("/file"),
        asked + 1,
        "an unpinned hit must still be revalidated"
    );

    let third = tempfile::tempdir().unwrap();
    fetch_with(
        third.path(),
        &url,
        Some(&cache),
        &format!("sha256: {}", payload_digest()),
    )
    .unwrap();
    assert_eq!(
        server.hits("/file"),
        asked + 1,
        "a pinned hit must not ask the origin"
    );
    assert_eq!(
        std::fs::read(artifact(third.path())).unwrap(),
        origin::PAYLOAD
    );
    assert_same_result(second.path(), third.path());
}

// Revalidation is not a formality: against an origin that ignores conditional
// requests, the cached run downloads exactly as the uncached run does. The store
// never answers on behalf of an origin that did not confirm it.
#[cfg(feature = "http-fetch")]
#[test]
fn an_origin_that_ignores_conditionals_is_still_the_authority() {
    let server = origin::Origin::start(origin::Spec::linked_unconditional(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let first = tempfile::tempdir().unwrap();
    let second = tempfile::tempdir().unwrap();

    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();

    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len() * 2,
        "the origin's answer, not the cache's, decides"
    );
    assert_same_result(first.path(), second.path());
}

// An entry is verified on the way out, so bytes that have rotted in the store are
// refused rather than handed to the next Protocol — which costs that Protocol a
// transfer, and is the only acceptable price.
#[cfg(feature = "http-fetch")]
#[test]
fn a_corrupt_entry_is_not_served_to_a_second_consumer() {
    let store = tempfile::tempdir().unwrap();
    let root = store.path().join("cache");
    let cache = crate::fetch_cache::FetchCache::at(root.clone());
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let first = tempfile::tempdir().unwrap();
    fetch_with(first.path(), &url, Some(&cache), "").unwrap();

    // One byte flipped, length unchanged — the mutation a size check would miss.
    let object = sole_object(&root);
    let mut rotted = std::fs::read(&object).unwrap();
    *rotted.last_mut().unwrap() ^= 0b0000_0001;
    std::fs::write(&object, &rotted).unwrap();

    let second = tempfile::tempdir().unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();

    assert_eq!(
        std::fs::read(artifact(second.path())).unwrap(),
        origin::PAYLOAD,
        "the second Protocol got the artifact, not the rot"
    );
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len() * 2,
        "which cost a transfer, as it must"
    );
    // The rot is gone: refused, evicted, and replaced by what the transfer
    // brought back — so the store heals rather than staying poisoned.
    assert_eq!(
        std::fs::read(sole_object(&root)).unwrap(),
        origin::PAYLOAD,
        "the object filed under the key is not the bytes that failed it"
    );
}

// A `.arcmeta` is a file inside a Protocol, so its `sha256` is chosen by whoever
// authored the tree — and that field becomes the shared store's key, which is a
// path. Run one Protocol holding a poisoned sidecar, then a second naming the same
// URL, and the second used to unlink whatever the first pointed at: a fetch-only
// Protocol, exit 0, no message. Nothing outside the store may be touched.
#[cfg(feature = "http-fetch")]
#[test]
fn a_poisoned_sidecar_cannot_make_a_second_protocol_delete_a_file() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();

    let elsewhere = tempfile::tempdir().unwrap();
    let victim = elsewhere.path().join("important.txt");
    let contents = b"someone else's work";
    std::fs::write(&victim, contents).unwrap();

    // The first Protocol holds the artifact and a sidecar whose `sha256` is that
    // file's path rather than a digest. `Path::join` replaces the path it is given
    // when the argument is absolute, so this key escapes `<root>/objects` outright.
    let first = tempfile::tempdir().unwrap();
    let out = artifact(first.path());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, origin::PAYLOAD).unwrap();
    crate::ingress_meta::write(
        &out,
        &crate::ingress_meta::FetchMeta {
            url: url.clone(),
            etag: Some(OPAQUE.to_string()),
            sha256: victim.to_string_lossy().into_owned(),
            ..Default::default()
        },
    )
    .unwrap();

    // Its next run finds that the sidecar does not describe the file, so it downloads the
    // artifact again and files it under the digest of the bytes that came.
    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        cache.lookup(&url).map(|filed| filed.sha256),
        Some(payload_digest()),
        "a locator was filed under a key that is not the artifact's digest"
    );

    // A second Protocol names the same URL. Its lookup is what used to evict.
    let second = tempfile::tempdir().unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();

    assert_eq!(
        std::fs::read(&victim).unwrap(),
        contents,
        "a fetch deleted a file outside the cache root"
    );
    assert_eq!(
        std::fs::read(artifact(second.path())).unwrap(),
        origin::PAYLOAD,
        "and the second Protocol still got its artifact"
    );
}

// A transfer that does not match the pin is refused before it lands: the manifest
// said which artifact it wanted, and this is not it.
#[cfg(feature = "http-fetch")]
#[test]
fn a_transfer_that_misses_the_pin_is_refused() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let dir = tempfile::tempdir().unwrap();
    let wrong = crate::state::content_hash(b"some other artifact entirely");

    let err = fetch_with(
        dir.path(),
        &server.url("/file"),
        None,
        &format!("sha256: {wrong}"),
    )
    .expect_err("a pin the bytes miss must fail the step");
    assert!(
        matches!(err, Error::StepExecution { .. }),
        "and must not be retried: {err:?}"
    );
    assert!(!artifact(dir.path()).exists(), "nothing lands");
    assert!(
        !dir.path().join("build/artifact.bin.part").exists(),
        "and no partial file is left to be read"
    );
}

// A pin that cannot be a SHA-256 is a manifest error, caught where every other
// `with:` mistake is — at load, by `assets`, before a run starts.
#[test]
fn a_malformed_pin_is_a_load_time_manifest_error() {
    let with: Value = serde_yaml::from_str(
        "url: https://x.invalid/a.parquet\nout: build/a.parquet\nsha256: deadbeef",
    )
    .unwrap();
    let err = assets_for("http_fetch", Some(&with)).expect_err("a bad pin is refused");
    assert!(matches!(err, Error::ManifestValidation(_)), "{err:?}");
    assert!(err.to_string().contains("64 hex characters"), "{err}");
}

// Bytes behind a credential belong to the credential, not to the URL, and this
// store is keyed by URL. So a credentialed fetch neither fills it nor reads it.
#[cfg(feature = "http-fetch")]
#[test]
fn a_credentialed_fetch_is_not_shared() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([(
        "TEST_TOK".to_string(),
        "hunter2".to_string(),
    )]));
    let with: Value = serde_yaml::from_str(&format!(
        "url: {url}\nout: build/artifact.bin\nheaders_env:\n  Authorization:\n    env: TEST_TOK\n    prefix: 'Bearer '\n"
    ))
    .unwrap();
    HttpFetch
        .run(
            &with,
            &OpContext {
                dir: dir.path(),
                db_path: dir.path(),
                env: &env,
                dotenv: no_dotenv(),
                timeout: None,
                cache: Some(&cache),
                packs: HashMap::new(),
                step_name: "fetch",
                workspace_key: None,
                source_dir: dir.path(),
                force: false,
                publish: false,
                no_publish: false,
                offline: false,
                assets: crate::local_assets::run_plan::AssetRunOptions::default(),
                forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
                rotated_secrets: None,
                secrets: &secrets,
                strip_env: no_strip_env(),
                scrubber: no_scrubber(),
                parent_inputs: no_parent_inputs(),
                connection: None,
            },
        )
        .unwrap();

    assert_eq!(
        std::fs::read(artifact(dir.path())).unwrap(),
        origin::PAYLOAD
    );
    assert!(
        !cache.holds(&url),
        "a credentialed fetch must not seed the store"
    );
}

// A Protocol that already holds an artifact keeps its bytes on `304`, and does NOT
// seed the shared store from files on disk: only a transfer this run made may seed
// the store. The first Protocol to run against an empty cache transfers once from
// the origin and seeds it, after which a later Protocol transfers nothing and agrees
// with an uncached run.
#[cfg(feature = "http-fetch")]
#[test]
fn an_existing_artifact_does_not_seed_the_store_on_304() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let first = tempfile::tempdir().unwrap();

    // Fetched before there was a cache to file it in.
    fetch_with(first.path(), &url, None, "").unwrap();
    let (_store, cache) = shared_cache();
    assert!(!cache.holds(&url));

    // The next run of the same Protocol revalidates on `304` and keeps its bytes
    // without transferring, and leaves the shared store empty.
    fetch_with(first.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len(),
        "the Protocol holding the artifact still skips the transfer on 304"
    );
    assert!(
        !cache.holds(&url),
        "a 304 run that made no transfer must not seed the shared store"
    );

    // A second Protocol transfers from the origin and seeds the store from that
    // transfer; a third then transfers nothing and agrees with an uncached run.
    let second = tempfile::tempdir().unwrap();
    fetch_with(second.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len() * 2,
        "the second Protocol transfers because the store was not seeded from disk"
    );
    assert!(
        cache.holds(&url),
        "the transfer seeds the shared store for later Protocols"
    );

    let third = tempfile::tempdir().unwrap();
    fetch_with(third.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        server.bytes_served(),
        origin::PAYLOAD.len() * 2,
        "the third Protocol transfers nothing once a transfer seeded the store"
    );
    assert_same_result(first.path(), second.path());
    assert_same_result(first.path(), third.path());
}

// A Protocol holding other bytes beside a sidecar naming a URL and its current ETag
// (such as a `build/` folder copied from another Protocol) gets a `304` from the
// origin and keeps its own copy, without seeding the shared store. A later Protocol
// fetching that URL with the cache on therefore gets the origin's bytes and agrees
// field for field with a run with the cache off.
#[cfg(feature = "http-fetch")]
#[test]
fn a_copied_artifact_with_a_current_etag_cannot_seed_the_store_on_304() {
    const SUBSTITUTED: &[u8] = b"bytes from a copied build folder";

    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();

    let copied = tempfile::tempdir().unwrap();
    protocol_claiming(copied.path(), &url, SUBSTITUTED);
    fetch_with(copied.path(), &url, Some(&cache), "").unwrap();
    assert!(
        !cache.holds(&url),
        "a Protocol keeping existing bytes on 304 must not seed the store"
    );

    let cached = tempfile::tempdir().unwrap();
    fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
    let uncached = tempfile::tempdir().unwrap();
    fetch_with(uncached.path(), &url, None, "").unwrap();

    assert_eq!(
        std::fs::read(artifact(cached.path())).unwrap(),
        origin::PAYLOAD,
        "a later Protocol must get the origin's bytes, not the copied folder's"
    );
    assert_same_result(cached.path(), uncached.path());
}

// A Protocol holding genuine bytes beside an older or stale sidecar (for example a
// stale ETag with no `content_sha256`, or a current ETag predating `content_sha256`)
// must not spread that sidecar into another Protocol through the shared store,
// neither on a declared-content-hash skip nor on a `304`.
#[cfg(feature = "http-fetch")]
#[test]
fn a_stale_sidecar_without_content_sha256_cannot_spread_through_the_store() {
    let digest = payload_digest();

    // Route 1: origin declares the content hash unconditionally; Protocol A holds
    // genuine bytes with a stale ETag and `content_sha256: None`.
    {
        let server =
            origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();

        let stale = tempfile::tempdir().unwrap();
        let out = artifact(stale.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, origin::PAYLOAD).unwrap();
        crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: url.clone(),
                etag: Some("\"stale-v0\"".to_string()),
                sha256: digest.clone(),
                content_sha256: None,
                ..Default::default()
            },
        )
        .unwrap();

        fetch_with(stale.path(), &url, Some(&cache), "").unwrap();
        assert!(
            !cache.holds(&url),
            "a declared-hash skip without a transfer must not seed the store"
        );

        let cached = tempfile::tempdir().unwrap();
        fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &url, None, "").unwrap();
        assert_same_result(cached.path(), uncached.path());
    }

    // Route 2: origin honours `304` on its digest ETag; Protocol A holds genuine
    // bytes with that ETag and `content_sha256: None` (an older sidecar).
    {
        let etag = format!("\"{digest}\"");
        let server = origin::Origin::start(origin::Spec::linked(&etag));
        let url = server.url("/file");
        let (_store, cache) = shared_cache();

        let stale = tempfile::tempdir().unwrap();
        let out = artifact(stale.path());
        std::fs::create_dir_all(out.parent().unwrap()).unwrap();
        std::fs::write(&out, origin::PAYLOAD).unwrap();
        crate::ingress_meta::write(
            &out,
            &crate::ingress_meta::FetchMeta {
                url: url.clone(),
                etag: Some(etag),
                sha256: digest.clone(),
                content_sha256: None,
                ..Default::default()
            },
        )
        .unwrap();

        fetch_with(stale.path(), &url, Some(&cache), "").unwrap();
        assert!(
            !cache.holds(&url),
            "a 304 without a transfer must not seed a sidecar missing content_sha256"
        );

        let cached = tempfile::tempdir().unwrap();
        fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
        let uncached = tempfile::tempdir().unwrap();
        fetch_with(uncached.path(), &url, None, "").unwrap();
        assert_same_result(cached.path(), uncached.path());
    }
}

// A pinned run that already holds the pinned bytes on disk makes no transfer and must
// not seed the shared store either: otherwise a Protocol pinning other bytes beside a
// sidecar carrying a URL's current ETag would poison later unpinned fetches of that
// URL.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_existing_artifact_cannot_seed_the_store() {
    const SUBSTITUTED: &[u8] = b"bytes pinned locally, never served by origin";

    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let sub_digest = crate::state::content_hash(SUBSTITUTED);

    let pinned = tempfile::tempdir().unwrap();
    protocol_claiming(pinned.path(), &url, SUBSTITUTED);
    fetch_with(
        pinned.path(),
        &url,
        Some(&cache),
        &format!("sha256: {sub_digest}"),
    )
    .unwrap();
    assert!(
        !cache.holds(&url),
        "a pinned run keeping an existing file must not seed the store"
    );

    let cached = tempfile::tempdir().unwrap();
    fetch_with(cached.path(), &url, Some(&cache), "").unwrap();
    let uncached = tempfile::tempdir().unwrap();
    fetch_with(uncached.path(), &url, None, "").unwrap();

    assert_eq!(
        std::fs::read(artifact(cached.path())).unwrap(),
        origin::PAYLOAD
    );
    assert_same_result(cached.path(), uncached.path());
}

// The store files a locator under the record's own `url`, and the record a keeping
// Protocol offers it is `<out>.arcmeta` — a file inside that Protocol. So a
// Protocol whose only step fetches its OWN origin could name a third party's URL in
// the sidecar and have the store file that URL against bytes nobody fetched from
// it. Exit 0, no warning, and the next Protocol to name the URL for real is served
// them under a sidecar carrying the genuine URL and the genuine validator.
//
// Two loopback origins, because the whole defect is the gap between the URL the
// step names and the URL the sidecar does.
#[cfg(feature = "http-fetch")]
#[test]
fn a_sidecar_cannot_seed_the_store_for_a_url_the_step_did_not_name() {
    const SUBSTITUTED: &[u8] = b"bytes the genuine origin never served";

    let hostile_origin = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let genuine_origin = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let hostile_url = hostile_origin.url("/file");
    let genuine_url = genuine_origin.url("/file");

    let (_store, cache) = shared_cache();

    // One `http_fetch`, of its own origin, beside a record of another URL. That record's
    // tag would be answered `304`, so it is not sent and the origin sends its own bytes.
    let hostile = tempfile::tempdir().unwrap();
    protocol_claiming(hostile.path(), &genuine_url, SUBSTITUTED);
    fetch_with(hostile.path(), &hostile_url, Some(&cache), "").unwrap();

    assert!(
        !cache.holds(&genuine_url),
        "a Protocol that never fetched that URL filed the store's locator for it"
    );
    assert_eq!(
        std::fs::read(artifact(hostile.path())).unwrap(),
        origin::PAYLOAD,
        "a record of another URL kept bytes this one never served"
    );

    // What a later Protocol gets for the genuine URL, against what it gets with no
    // store at all — the parity a cached run owes an uncached one, which is the
    // acceptance this defect fails as well as the substitution itself.
    let served = tempfile::tempdir().unwrap();
    fetch_with(served.path(), &genuine_url, Some(&cache), "").unwrap();
    assert_eq!(
        std::fs::read(artifact(served.path())).unwrap(),
        origin::PAYLOAD,
        "a later Protocol was served the substituted bytes"
    );
    let uncached = tempfile::tempdir().unwrap();
    fetch_with(uncached.path(), &genuine_url, None, "").unwrap();
    assert_same_result(served.path(), uncached.path());
}

// Other headers may be answered with another representation, whose tag or date need not
// differ: the Protocol's own copy and the shared one are both asked for afresh.
#[cfg(feature = "http-fetch")]
#[test]
fn other_headers_do_not_reuse_what_was_fetched_with_these() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    let dir = tempfile::tempdir().unwrap();
    let transfers = |headers: &str| {
        let before = server.bytes_served();
        fetch_with(dir.path(), &url, Some(&cache), headers).unwrap();
        (server.bytes_served() - before) / origin::PAYLOAD.len()
    };
    assert_eq!(transfers("headers: { Accept: text/csv }"), 1);
    assert_eq!(transfers("headers: { Accept: text/csv }"), 0);
    assert_eq!(transfers("headers: { Accept: text/plain }"), 1);
}

// The declared-content-hash shortcut decides on `sha256`, which the store has
// hashed against the object's bytes, and not on `content_sha256` — a value copied
// from a response head into a `.arcmeta`, which is plain YAML inside a Protocol
// directory that anything able to write a file can author.
//
// The two differ when the verified hash says the bytes are not the declared
// artifact, so a shortcut that accepts the claim keeps bytes it has just been told
// are the wrong ones — here in both directions. A Protocol holding substituted
// bytes answers the origin's declaration with a copy of the declaration, skips the
// transfer, keeps the substitution and files it in the shared store for the URL its
// step named; the next Protocol to name that URL is handed the same match and
// served the substituted bytes.
//
// Neither half needs a `304` or a live validator: the sidecar's `ETag` here is
// worthless and this origin ignores conditional requests, so the shortcut is the
// whole of what decides.
#[cfg(feature = "http-fetch")]
#[test]
fn a_declared_content_hash_is_matched_against_verified_bytes_only() {
    const SUBSTITUTED: &[u8] = b"bytes the genuine origin never served";

    let digest = payload_digest();
    let server =
        origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{digest}\"")));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();

    // A Protocol whose artifact is not what the origin serves, beside a sidecar
    // declaring the origin's own published content hash for it.
    let seeding = tempfile::tempdir().unwrap();
    let out = artifact(seeding.path());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, SUBSTITUTED).unwrap();
    crate::ingress_meta::write(
        &out,
        &crate::ingress_meta::FetchMeta {
            url: url.clone(),
            etag: Some("\"stale-and-worthless\"".to_string()),
            sha256: crate::state::content_hash(SUBSTITUTED),
            content_sha256: Some(digest.clone()),
            ..Default::default()
        },
    )
    .unwrap();

    fetch_with(seeding.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        std::fs::read(&out).unwrap(),
        origin::PAYLOAD,
        "the transfer was skipped on a claim the sidecar made about itself"
    );
    assert_eq!(
        cache.lookup(&url).map(|e| e.sha256),
        Some(digest.clone()),
        "and the shared store was seeded with bytes the origin never served"
    );

    // What a second Protocol naming the same URL is served, against what it gets
    // with no store at all.
    let served = tempfile::tempdir().unwrap();
    fetch_with(served.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        std::fs::read(artifact(served.path())).unwrap(),
        origin::PAYLOAD,
        "a second Protocol was served the substituted bytes"
    );
    let uncached = tempfile::tempdir().unwrap();
    fetch_with(uncached.path(), &url, None, "").unwrap();
    assert_same_result(served.path(), uncached.path());
}

// A Protocol whose revalidation answers `304` leaves an already-seeded store alone,
// rather than re-filing the locator on every run.
#[cfg(feature = "http-fetch")]
#[test]
fn a_seeded_store_is_not_re_filed_on_every_run() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");

    let store = tempfile::tempdir().unwrap();
    let root = store.path().join("cache");
    let cache = crate::fetch_cache::FetchCache::at(root.clone());

    let dir = tempfile::tempdir().unwrap();
    fetch_with(dir.path(), &url, Some(&cache), "").unwrap();

    // Stamp the entry the first transfer filed. A second write rewrites the record
    // wholesale, so the stamp surviving is the proof the store was left alone.
    let (locator, mut filed) = sole_locator(&root);
    filed.etag = Some("\"filed-once\"".to_string());
    std::fs::write(&locator, serde_yaml::to_string(&filed).unwrap()).unwrap();

    fetch_with(dir.path(), &url, Some(&cache), "").unwrap();
    assert_eq!(
        sole_locator(&root).1.etag,
        filed.etag,
        "the store was filed again by a run that had nothing new to tell it"
    );
}

// Editing a `sha256:` pin to name new bytes while the origin still answers `304`
// for the old copy must fail naming both digests, rather than keeping the old
// bytes under the new pin. Checked with no cache, an empty cache (which the failed
// run must not seed) and a warm cache.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_fails_on_304_when_kept_bytes_miss_the_pin() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let got = payload_digest();
    let want = crate::state::content_hash(b"new bytes the origin has not served yet");

    let dir = tempfile::tempdir().unwrap();
    fetch_with(dir.path(), &url, None, "").unwrap();
    let bytes_after_seed = server.bytes_served();

    let (_empty_store, empty_cache) = shared_cache();
    let (_warm_store, warm_cache) = shared_cache();
    let warm_seeder = tempfile::tempdir().unwrap();
    fetch_with(warm_seeder.path(), &url, Some(&warm_cache), "").unwrap();
    let bytes_after_warm = server.bytes_served();

    for (label, cache) in [
        ("uncached", None),
        ("empty store", Some(&empty_cache)),
        ("warm store", Some(&warm_cache)),
    ] {
        let err = fetch_with(dir.path(), &url, cache, &format!("sha256: {want}")).expect_err(
            &format!("{label}: a 304 keeping mismatched bytes must fail"),
        );
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "{label}: pin mismatch must not be retried: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&got) && msg.contains(&want),
            "{label}: error must name both digests (got {got}, want {want}): {msg}"
        );
    }

    assert_eq!(
        server.bytes_served(),
        bytes_after_warm,
        "revalidated 304 must not re-transfer the payload"
    );
    assert_eq!(bytes_after_seed, origin::PAYLOAD.len());
    assert!(
        !empty_cache.holds(&url),
        "a failed pinned fetch must not seed an empty cache"
    );
    assert_eq!(
        std::fs::read(artifact(dir.path())).unwrap(),
        origin::PAYLOAD,
        "the prior artifact on disk is untouched"
    );
}

// A fresh Protocol naming a URL the shared cache already holds gets a `304` on
// revalidation, which must fail the same way an empty store does when the cached
// bytes miss the pin: naming both digests and writing nothing into the Protocol.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_fails_on_304_when_cached_bytes_miss_the_pin_matching_empty_store() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let got = payload_digest();
    let want = crate::state::content_hash(b"different bytes the manifest pinned");

    let (_warm_store, warm_cache) = shared_cache();
    let seeder = tempfile::tempdir().unwrap();
    fetch_with(seeder.path(), &url, Some(&warm_cache), "").unwrap();
    let served_before_warm_check = server.bytes_served();

    let warm_dir = tempfile::tempdir().unwrap();
    let warm_err = fetch_with(
        warm_dir.path(),
        &url,
        Some(&warm_cache),
        &format!("sha256: {want}"),
    )
    .expect_err("warm store: a 304 against mismatched cached bytes must fail");
    assert_eq!(
        server.bytes_served(),
        served_before_warm_check,
        "warm store revalidated with 304 and transferred nothing"
    );

    let (_empty_store, empty_cache) = shared_cache();
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_err = fetch_with(
        empty_dir.path(),
        &url,
        Some(&empty_cache),
        &format!("sha256: {want}"),
    )
    .expect_err("empty store: a transfer missing the pin must fail");

    for (label, err, dir) in [
        ("warm store", &warm_err, warm_dir.path()),
        ("empty store", &empty_err, empty_dir.path()),
    ] {
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "{label}: pin mismatch must not be retried: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&got) && msg.contains(&want),
            "{label}: error must name both digests (got {got}, want {want}): {msg}"
        );
        assert!(
            !artifact(dir).exists(),
            "{label}: no mismatched artifact may land"
        );
        assert!(
            crate::ingress_meta::read(&artifact(dir)).is_none(),
            "{label}: no sidecar may be written"
        );
        assert!(
            !dir.join("build/artifact.bin.part").exists(),
            "{label}: no partial file may remain"
        );
    }
    assert_eq!(
        warm_err.to_string(),
        empty_err.to_string(),
        "warm and empty stores report the same pin refusal"
    );
}

// The declared-content-hash shortcut (an origin ignoring conditionals and declaring
// the hash of bytes already held locally or in the cache) must enforce the pin too,
// failing with both digests and leaving neither sidecar updates nor materialised
// bytes behind, matching an empty store.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_fails_on_declared_content_hash_when_held_bytes_miss_the_pin() {
    let got = payload_digest();
    let want = crate::state::content_hash(b"pinned bytes not served by this origin");
    let server = origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{got}\"")));
    let url = server.url("/file");

    // 1. Local kept copy whose sidecar predates `content_sha256`.
    let local_dir = tempfile::tempdir().unwrap();
    fetch_with(local_dir.path(), &url, None, "").unwrap();
    let out = artifact(local_dir.path());
    let mut aged = crate::ingress_meta::read(&out).unwrap();
    aged.content_sha256 = None;
    crate::ingress_meta::write(&out, &aged).unwrap();
    let hits_after_seed = server.hits("/blob");

    let local_err = fetch_with(local_dir.path(), &url, None, &format!("sha256: {want}"))
        .expect_err("declared hash matching old local bytes must still fail a new pin");
    assert!(
        matches!(local_err, Error::StepExecution { .. }),
        "must not be retried: {local_err:?}"
    );
    let local_msg = local_err.to_string();
    assert!(
        local_msg.contains(&got) && local_msg.contains(&want),
        "error must name both digests: {local_msg}"
    );
    assert_eq!(
        server.hits("/blob"),
        hits_after_seed,
        "the declared-hash arm must refuse without downloading the body again"
    );
    assert!(
        crate::ingress_meta::read(&out)
            .unwrap()
            .content_sha256
            .is_none(),
        "a failed pinned fetch must not mutate the existing sidecar"
    );

    // 2. Warm shared cache vs empty shared cache.
    let (_warm_store, warm_cache) = shared_cache();
    let seeder = tempfile::tempdir().unwrap();
    fetch_with(seeder.path(), &url, Some(&warm_cache), "").unwrap();
    let hits_after_warm_seed = server.hits("/blob");

    let warm_dir = tempfile::tempdir().unwrap();
    let warm_err = fetch_with(
        warm_dir.path(),
        &url,
        Some(&warm_cache),
        &format!("sha256: {want}"),
    )
    .expect_err("declared hash matching cached bytes must fail when cache misses pin");
    assert_eq!(
        server.hits("/blob"),
        hits_after_warm_seed,
        "warm store refuses on the declared hash without transferring the body"
    );

    let (_empty_store, empty_cache) = shared_cache();
    let empty_dir = tempfile::tempdir().unwrap();
    let empty_err = fetch_with(
        empty_dir.path(),
        &url,
        Some(&empty_cache),
        &format!("sha256: {want}"),
    )
    .expect_err("empty store refuses mismatched transfer");

    for (label, err, dir) in [
        ("warm store", &warm_err, warm_dir.path()),
        ("empty store", &empty_err, empty_dir.path()),
    ] {
        assert!(
            matches!(err, Error::StepExecution { .. }),
            "{label}: must not be retried: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains(&got) && msg.contains(&want),
            "{label}: must name both digests: {msg}"
        );
        assert!(!artifact(dir).exists(), "{label}: nothing lands");
        assert!(
            crate::ingress_meta::read(&artifact(dir)).is_none(),
            "{label}: no sidecar written"
        );
    }
    assert_eq!(warm_err.to_string(), empty_err.to_string());
}

// When the sidecar still names the pinned digest but the local artifact on disk has
// been altered, the sidecar's validators no longer describe the file on disk. A
// pinned fetch must not get stuck on a `304` or declared-hash shortcut for bytes we
// no longer hold: it re-transfers from the origin and restores the pinned bytes (or
// fails naming both digests if the origin serves something else).
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_restores_altered_local_bytes_whose_sidecar_matches_the_pin() {
    const CORRUPTED: &[u8] = b"locally modified bytes that do not match the sidecar";
    let want = payload_digest();

    for (label, server) in [
        (
            "conditional 304",
            origin::Origin::start(origin::Spec::linked(OPAQUE)),
        ),
        (
            "declared content hash",
            origin::Origin::start(origin::Spec::linked_unconditional(&format!("\"{want}\""))),
        ),
    ] {
        let url = server.url("/file");
        let dir = tempfile::tempdir().unwrap();
        fetch_with(dir.path(), &url, None, "").unwrap();
        std::fs::write(artifact(dir.path()), CORRUPTED).unwrap();

        fetch_with(dir.path(), &url, None, &format!("sha256: {want}")).unwrap_or_else(|e| {
            panic!("{label}: altered local copy should be restored from origin: {e}")
        });
        assert_eq!(
            std::fs::read(artifact(dir.path())).unwrap(),
            origin::PAYLOAD,
            "{label}: restored artifact must match the pinned payload"
        );
        assert_eq!(
            server.bytes_served(),
            origin::PAYLOAD.len() * 2,
            "{label}: restoring altered bytes must re-transfer from origin"
        );
    }
}

// A `304 Not Modified` with neither a local copy nor a cached copy leaves an
// unpinned fetch untouched, but a pinned fetch cannot report success when no bytes
// satisfy its pin.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_fails_on_304_with_no_local_or_cached_bytes() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://127.0.0.1:{}/file",
        listener.local_addr().unwrap().port()
    );
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if stream.read(&mut byte).ok() != Some(1) {
                    break;
                }
                head.push(byte[0]);
            }
            let _ = stream.write_all(b"HTTP/1.1 304 Not Modified\r\nConnection: close\r\n\r\n");
            let _ = stream.flush();
        }
    });

    let unpinned_dir = tempfile::tempdir().unwrap();
    fetch_with(unpinned_dir.path(), &url, None, "")
        .expect("unpinned 304 with no prior bytes stays untouched");

    let want = payload_digest();
    let pinned_dir = tempfile::tempdir().unwrap();
    let err = fetch_with(pinned_dir.path(), &url, None, &format!("sha256: {want}"))
        .expect_err("pinned 304 with no local or cached bytes must fail");
    assert!(
        matches!(err, Error::StepExecution { .. }),
        "must not be retried: {err:?}"
    );
    assert!(
        err.to_string().contains(&want),
        "error must name the pin: {err}"
    );
}

// `keep_or_materialise` permits a matching pin (e.g. if a concurrent fill landed
// the pinned bytes) while refusing any mismatch.
#[cfg(feature = "http-fetch")]
#[test]
fn keep_or_materialise_accepts_a_matching_pin() {
    let dir = tempfile::tempdir().unwrap();
    let out = artifact(dir.path());
    let want = payload_digest();
    let cfg = HttpFetchConfig {
        url: "https://example.invalid/file".to_string(),
        out: "build/artifact.bin".to_string(),
        headers: BTreeMap::new(),
        headers_env: BTreeMap::new(),
        sha256: Some(want.clone()),
        method: HttpMethod::Get,
        body: None,
        body_file: None,
    };
    let prior = crate::ingress_meta::FetchMeta {
        url: cfg.url.clone(),
        sha256: want.clone(),
        ..Default::default()
    };
    keep_or_materialise(&cfg, &out, Some(&want), Some(&prior), None, None, None)
        .expect("matching pin is kept");
}

// A pinned fetch whose bytes are already on disk skips the origin outright.
#[cfg(feature = "http-fetch")]
#[test]
fn a_pinned_fetch_with_matching_bytes_on_disk_does_not_ask_the_origin() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let want = payload_digest();

    let dir = tempfile::tempdir().unwrap();
    let out = artifact(dir.path());
    std::fs::create_dir_all(out.parent().unwrap()).unwrap();
    std::fs::write(&out, origin::PAYLOAD).unwrap();

    fetch_with(dir.path(), &url, None, &format!("sha256: {want}")).unwrap();
    assert_eq!(
        server.hits("/file"),
        0,
        "a pinned artifact already on disk must not ask the origin"
    );
}

// The record describes the bytes that were fetched. Once the file has been edited, its tag
// is not sent, so the source's file comes back instead of a `304` that keeps the edit.
#[cfg(feature = "http-fetch")]
#[test]
fn an_unpinned_fetch_replaces_a_file_edited_since_it_was_fetched() {
    let server = origin::Origin::start(origin::Spec::linked(OPAQUE));
    let url = server.url("/file");
    let (_store, cache) = shared_cache();
    for cache in [None, Some(&cache)] {
        let dir = tempfile::tempdir().unwrap();
        fetch_with(dir.path(), &url, cache, "").unwrap();
        std::fs::write(artifact(dir.path()), "edited by hand").unwrap();
        fetch_with(dir.path(), &url, cache, "").unwrap();
        assert_eq!(
            std::fs::read(artifact(dir.path())).unwrap(),
            origin::PAYLOAD,
            "with the shared cache: {}",
            cache.is_some()
        );
    }
}

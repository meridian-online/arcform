//! End-to-end for the `image_embed` operator: `arc run` over a table of image paths.
//!
//! The routine tests use a model of a few hundred bytes, written here as ONNX and
//! served as the pack: it averages each colour channel, so the vector of a plain
//! colour is worked out by hand. The test of the real model downloads 350 MB, so it is
//! `#[ignore]`d and runs in the shared operator step of ci.yml's test-uv-operators job.
#![cfg(feature = "image-embed")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output};

use image::{Rgb, RgbImage};
use serde_json::json;
use sha2::{Digest, Sha256};

fn sha256_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The digest a pack holding the one file `name` has.
fn pack_sha(name: &str, file_sha: &str) -> String {
    sha256_hex(format!("{name}\0{file_sha}\n").as_bytes())
}

/// A protobuf field holding `bytes`. Every length here fits two bytes of varint.
fn field(number: u8, bytes: &[u8]) -> Vec<u8> {
    assert!(bytes.len() < 1 << 14);
    let mut out = vec![number << 3 | 2];
    if bytes.len() < 128 {
        out.push(bytes.len() as u8);
    } else {
        out.push((bytes.len() & 127) as u8 | 128);
        out.push((bytes.len() >> 7) as u8);
    }
    out.extend(bytes);
    out
}

/// An ONNX model whose vector for an image is the average of each colour channel.
fn channel_averages() -> Vec<u8> {
    let node = |input: &str, output: &str, op: &str| {
        [
            field(1, input.as_bytes()),
            field(2, output.as_bytes()),
            field(4, op.as_bytes()),
        ]
        .concat()
    };
    let tensor = |name: &str, dims: &[u8]| {
        let shape: Vec<u8> = dims.iter().flat_map(|d| field(1, &[8, *d])).collect();
        let of_floats = [vec![8, 1], field(2, &shape)].concat();
        [field(1, name.as_bytes()), field(2, &field(1, &of_floats))].concat()
    };
    let graph = [
        field(1, &node("pixel_values", "averages", "GlobalAveragePool")),
        field(1, &node("averages", "image_embeds", "Flatten")),
        field(2, b"channel_averages"),
        field(11, &tensor("pixel_values", &[1, 3, 1, 1])),
        field(12, &tensor("image_embeds", &[1, 3])),
    ]
    .concat();
    [vec![8, 8], field(7, &graph), field(8, &[16, 13])].concat()
}

/// Serve `body` to one request, at the address returned.
fn serve_once(body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/model.onnx", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0u8; 4096]);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
    });
    url
}

struct Protocol {
    root: tempfile::TempDir,
    dir: PathBuf,
    /// The catalogue naming the small model, or `None` for the one arc ships.
    catalogue: Option<PathBuf>,
}

impl Protocol {
    /// A Protocol reading `paths` (rows of a SQL `VALUES`), with the small model
    /// downloaded and pinned.
    fn new(paths: &str, extra: &str) -> Self {
        let model = channel_averages();
        let file_sha = sha256_hex(&model);
        let pack = pack_sha("model.onnx", &file_sha);
        let root = tempfile::tempdir().unwrap();
        let catalogue = root.path().join("catalogue.json");
        let bytes = model.len();
        let entry = json!([{
            "id": "clip-vit-b32",
            "name": "Channel averages",
            "description": "Test model",
            "operators": ["image_embed"],
            "policy": "pinned",
            "revisions": [{
                "rev": "test",
                "released_at": "2026-01-01",
                "source": { "Files": [{
                    "rel_path": "model.onnx",
                    "url": serve_once(model),
                    "sha256": file_sha,
                    "download_bytes": bytes,
                }]},
                "pack_sha256": pack,
                "licence": "MIT",
                "attribution_url": "https://example.invalid/model",
            }],
        }]);
        std::fs::write(&catalogue, entry.to_string()).unwrap();
        let protocol = Self::with(root, Some(catalogue), "test", &pack, paths, extra);
        protocol.ok(&["assets", "pull", "clip-vit-b32"]);
        protocol
    }

    fn with(
        root: tempfile::TempDir,
        catalogue: Option<PathBuf>,
        rev: &str,
        pack: &str,
        paths: &str,
        extra: &str,
    ) -> Self {
        let dir = root.path().join("protocol");
        std::fs::create_dir_all(dir.join("models")).unwrap();
        std::fs::create_dir_all(dir.join("img")).unwrap();
        std::fs::write(
            dir.join("arcform.yaml"),
            format!(
                "name: images\nengine: duckdb\ndb: work.duckdb\npacks:\n  clip-vit-b32:\n    rev: \"{rev}\"\n    sha256: \"{pack}\"\ndefaults:\n  retry:\n    max_attempts: 1\n    backoff_sec: 0\nsteps:\n  - name: photos\n    sql: models/photos.sql\n  - name: vectors\n    op: image_embed@1\n    with:\n      input: photos\n      output: vectors\n      column: path\n{extra}"
            ),
        )
        .unwrap();
        std::fs::write(
            dir.join("models/photos.sql"),
            format!(
                "CREATE OR REPLACE TABLE photos AS SELECT * FROM (VALUES {paths}) AS t(id, path);\n"
            ),
        )
        .unwrap();
        Self {
            root,
            dir,
            catalogue,
        }
    }

    fn image(&self, name: &str, image: &RgbImage) {
        image.save(self.dir.join("img").join(name)).unwrap();
    }

    fn arc(&self, args: &[&str]) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_arc"));
        command
            .args(args)
            .current_dir(&self.dir)
            .env("ARCFORM_ASSETS_DIR", self.root.path().join("assets"))
            .env("ARCFORM_HISTORY_DIR", self.root.path().join("history"))
            .env_remove("ARCFORM_OFFLINE");
        match &self.catalogue {
            Some(path) => command.env("ARCFORM_ASSETS_CATALOGUE", path),
            None => command.env_remove("ARCFORM_ASSETS_CATALOGUE"),
        };
        command.output().expect("spawn arc")
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.arc(args);
        assert!(
            out.status.success(),
            "arc {args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let db = duckdb::Connection::open(self.dir.join("work.duckdb")).unwrap();
        let mut statement = db.prepare(sql).unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }
}

fn plain(colour: [u8; 3]) -> RgbImage {
    RgbImage::from_pixel(40, 30, Rgb(colour))
}

/// Red is (1 - 0.4815) / 0.2686 = 1.930 above its channel's mean in standard
/// deviations, no green is -1.752 and no blue -1.480; the vector is that, over its
/// length of 2.998.
#[test]
fn each_image_has_its_vector_and_every_row_and_column_is_kept() {
    let p = Protocol::new(
        "(1, 'img/red.png'), (2, NULL), (3, 'img/blue.jpg'), (4, 'img/red.png')",
        "",
    );
    p.image("red.png", &plain([255, 0, 0]));
    p.image("blue.jpg", &plain([0, 0, 255]));
    // The model is on this machine, so nothing more is asked of the network.
    p.ok(&["run", "--offline"]);

    let shown = "SELECT concat_ws('|', id, coalesce(path, 'null'), typeof(embedding), \
        coalesce(list_transform(embedding, lambda x: round(x, 2))::VARCHAR, 'null')) FROM vectors";
    let rows = p.rows(shown);
    assert_eq!(rows[0], "1|img/red.png|FLOAT[]|[0.64, -0.58, -0.49]");
    assert_eq!(rows[1], "2|null|FLOAT[]|null");
    assert!(
        rows[2].starts_with("3|img/blue.jpg|FLOAT[]|[-0.5"),
        "{rows:?}"
    );
    assert_eq!(rows[3], "4|img/red.png|FLOAT[]|[0.64, -0.58, -0.49]");
    assert_eq!(rows.len(), 4);

    let again = p.ok(&["run", "--offline"]);
    assert!(
        String::from_utf8_lossy(&again.stdout).contains("0 steps"),
        "an unchanged run made the vectors again:\n{}",
        String::from_utf8_lossy(&again.stdout)
    );
}

#[test]
fn an_image_that_cannot_be_read_stops_the_step_or_is_skipped_and_counted() {
    let paths = "(1, 'img/red.png'), (2, 'img/gone.png'), (3, 'img/notes.png')";
    let stops = Protocol::new(paths, "");
    stops.image("red.png", &plain([255, 0, 0]));
    let out = stops.arc(&["run"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "a missing image passed");
    assert!(
        stderr.contains("row 2 of 'path', 'img/gone.png'"),
        "the image is not named:\n{stderr}"
    );
    assert!(
        stops
            .rows("SELECT table_name FROM information_schema.tables WHERE table_name = 'vectors'")
            .is_empty(),
        "a failed step left its table"
    );

    let skips = Protocol::new(paths, "      on_error: skip\n");
    skips.image("red.png", &plain([255, 0, 0]));
    std::fs::write(skips.dir.join("img/notes.png"), "not an image").unwrap();
    let out = skips.ok(&["run"]);
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(stderr.contains("2 of 3 rows have no vector"), "{stderr}");
    assert_eq!(
        skips.rows("SELECT id || '|' || (embedding IS NULL) FROM vectors"),
        ["1|false", "2|true", "3|true"]
    );
}

/// The model arc ships, on pictures whose likeness is plain: two red discs and two
/// blue-and-white checks, each pair drawn at its own size. The model is downloaded
/// once, and the run after it is offline.
#[test]
#[ignore = "downloads the 350 MB model; ci.yml's test-uv-operators job runs it"]
fn the_shipped_model_places_like_pictures_together_offline() {
    const REV: &str = "2024-10";
    const PACK: &str = "bd47c04fd099228725cc6de90e40f0a1a9e574cd1917f98eb6181eb19fa1ae02";
    let p = Protocol::with(
        tempfile::tempdir().unwrap(),
        None,
        REV,
        PACK,
        "(1, 'img/disc_a.png'), (2, 'img/disc_b.png'), (3, 'img/check_a.png'), (4, 'img/check_b.png')",
        "",
    );
    let disc = |w: u32, h: u32, r: u32| {
        RgbImage::from_fn(w, h, |x, y| {
            let (dx, dy) = (x.abs_diff(w / 2), y.abs_diff(h / 2));
            Rgb(if dx * dx + dy * dy < r * r {
                [220, 20, 20]
            } else {
                [255, 255, 255]
            })
        })
    };
    let check = |w: u32, h: u32, side: u32| {
        RgbImage::from_fn(w, h, |x, y| {
            Rgb(if (x / side + y / side).is_multiple_of(2) {
                [20, 40, 200]
            } else {
                [255, 255, 255]
            })
        })
    };
    p.image("disc_a.png", &disc(320, 240, 90));
    p.image("disc_b.png", &disc(400, 400, 120));
    p.image("check_a.png", &check(320, 240, 40));
    p.image("check_b.png", &check(400, 400, 50));

    p.ok(&["assets", "pull", "clip-vit-b32"]);
    p.ok(&["run", "--offline"]);
    assert_eq!(
        p.rows(
            "SELECT DISTINCT len(embedding) || '|' || round(list_dot_product(embedding, embedding), 3) FROM vectors"
        ),
        ["512|1.0"]
    );
    assert_eq!(
        p.rows(
            "SELECT a.id || '>' || arg_max(b.id, list_cosine_similarity(a.embedding, b.embedding)) \
             FROM vectors a JOIN vectors b ON a.id <> b.id GROUP BY a.id ORDER BY a.id"
        ),
        ["1>2", "2>1", "3>4", "4>3"]
    );
}

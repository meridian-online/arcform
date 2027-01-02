//! The operators that run a script the Protocol carries, pinned by its digest, with its
//! packages pinned by version: `bun@1` (JavaScript and TypeScript) and `uvr@1` (R), and
//! the checks they share with `uv@1` (Python), which lives in `uv.rs`.
//!
//! Neither tool takes a pinned package on its command line, as `uv run --with` does, so
//! each operator runs a copy of the script, made from the bytes the digest was checked
//! against, in a temporary directory that is removed afterwards:
//!
//! * `bun@1` puts the copy beside a `package.json` naming the pins, and installs them there.
//! * `uvr@1` ends the copy with the header uvr reads its pins from.
//!
//! The step's working directory is still the Protocol's, so a script reads and writes its
//! data by paths relative to that.

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;
use serde_yaml::Value;

use crate::engine::{AnswerDir, StepOutput};
use crate::error::{Error, Result};
use crate::operator::datapackage_describe::parse_finetype_version;
use crate::operator::process::{OutputMode, run_process, run_process_with_env, run_process_within};
use crate::operator::{OpAssets, OpContext, Operator};

/// Whether `op` runs a script the Protocol carries, which arc cannot see inside: such a
/// step names its secrets under `secrets:` as a `command:` step does, and its script is
/// read for the parameters it uses.
pub(crate) fn runs_a_carried_script(op: &str) -> bool {
    matches!(op, "uv" | "bun" | "uvr")
}

/// The four keys every one of these operators needs.
pub(super) struct CarriedScript<'a> {
    pub op: &'static str,
    pub script: &'a str,
    pub sha256: &'a str,
    pub reads: &'a [String],
    pub produces: &'a [String],
}

impl CarriedScript<'_> {
    /// Refuse a step that names no script, reads or produces nothing, or gives a digest
    /// that is not lowercase SHA-256 hex.
    pub(super) fn validate(&self) -> Result<()> {
        let op = self.op;
        let refuse = |why: String| Err(Error::ManifestValidation(format!("{op}: {why}")));
        if self.script.trim().is_empty() {
            return refuse(
                "`script:` is blank — it names the file this step runs, relative to the \
                 protocol directory."
                    .to_string(),
            );
        }
        // Absent and empty are refused identically because they cost the same thing: a
        // step with no edges is a graph island either way.
        for (field, values, what) in [
            (
                "reads",
                self.reads,
                "what it consumes, so a changed input marks it stale",
            ),
            (
                "produces",
                self.produces,
                "what it writes, so a step downstream of it can go stale in turn",
            ),
        ] {
            if values.iter().all(|v| v.trim().is_empty()) {
                return refuse(format!(
                    "`{field}:` declares nothing. A `{op}@1` step must name {what} — that \
                     declaration is what puts it in the asset graph, and a script step the \
                     graph cannot see is the defect this operator exists to close. Use \
                     `command:` if you genuinely want a step nothing tracks."
                ));
            }
        }
        let digest = self.sha256.trim();
        if digest.len() != 64 || !digest.chars().all(|c| c.is_ascii_hexdigit()) {
            return refuse(format!(
                "`sha256:` must be 64 hex characters — the SHA-256 of {}. Got {} \
                 character(s). `shasum -a 256 {}` prints it.",
                self.script,
                digest.len(),
                self.script
            ));
        }
        if digest.chars().any(|c| c.is_ascii_uppercase()) {
            return refuse(format!(
                "`sha256:` is compared as text against a lowercase hex digest, so write it \
                 lowercase: {}",
                digest.to_ascii_lowercase()
            ));
        }
        Ok(())
    }

    /// The declared reads and produces, each name's kind read from how it is written: a
    /// person wrote these with no parser behind them, as they do a `depends_on:`.
    pub(super) fn assets(&self) -> OpAssets {
        let named = |names: &[String]| -> Vec<String> {
            names
                .iter()
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty())
                .collect()
        };
        let mut assets = OpAssets::default();
        for name in named(self.reads) {
            let kind = crate::asset_kind::default_kind_for_declared_name(&name);
            assets.record_reads(name, kind);
        }
        for name in named(self.produces) {
            let kind = crate::asset_kind::default_kind_for_declared_name(&name);
            assets.record_produces(name, kind);
        }
        assets
    }

    /// Read the script's bytes relative to `dir`, refusing directories/non-regular files
    /// and unreadable files. Author-written static paths (including shared scripts such as
    /// `../../scripts/shared.py`) resolve from `dir` and are authenticated by `sha256:`;
    /// templated `{{column}}` paths are contained separately by block preflight and tree
    /// checks.
    pub(super) fn read_script_file(op: &str, script: &str, dir: &Path) -> Result<Vec<u8>> {
        let path = dir.join(script.trim());
        let meta = std::fs::metadata(&path).map_err(|e| {
            refused(
                op,
                e.kind(),
                format!(
                    "the script {script} is not readable at {}: {e}. `{op}@1` runs a file the \
                     Protocol carries; it does not fetch one.",
                    path.display()
                ),
            )
        })?;
        if !meta.is_file() {
            return Err(refused(
                op,
                std::io::ErrorKind::InvalidInput,
                format!(
                    "the script {script} is not a regular file at {}. `{op}@1` runs a file \
                     the Protocol carries.",
                    path.display()
                ),
            ));
        }
        std::fs::read(&path).map_err(|e| {
            refused(
                op,
                e.kind(),
                format!(
                    "the script {script} is not readable at {}: {e}. `{op}@1` runs a file the \
                     Protocol carries; it does not fetch one.",
                    path.display()
                ),
            )
        })
    }

    /// The script's bytes, once they match the digest.
    ///
    /// Both refusals are NON-retryable [`Error::StepExecution`]: a script that is absent
    /// or differs will be so again on the second attempt.
    pub(super) fn pinned_bytes(&self, dir: &Path) -> Result<Vec<u8>> {
        let (op, script) = (self.op, self.script);
        let bytes = Self::read_script_file(op, script, dir)?;
        let found = crate::state::content_hash(&bytes);
        let expected = self.sha256.trim();
        if found != expected {
            return Err(refused(
                op,
                std::io::ErrorKind::InvalidData,
                format!(
                    "the script {script} does not match the digest this step pins.\n  \
                     expected  {expected}\n  found     {found}\nA `{op}@1` step addresses \
                     exact bytes, so editing the script is a manifest edit as well. If the \
                     new bytes are the ones you want, set `sha256: {found}`."
                ),
            ));
        }
        Ok(bytes)
    }
}

/// Strip the outer `step '<op>' failed:` wrapper from [`Error::StepExecution`] so tree
/// checks can prefix the step's own manifest name without repeating `step '...' failed:`.
#[cfg(feature = "cli")]
fn plain_reason(err: Error) -> String {
    match err {
        Error::StepExecution { source, .. } => source.to_string(),
        other => other.to_string(),
    }
}

/// Verify a carried-script operator step (`uv`, `bun`, `uvr`) against its script file
/// resolved from `dir`: validates the config, ensures the script is a readable regular
/// file, hashes its bytes against `sha256`, and runs the operator's pre-spawn script
/// header checks (PEP 723 dependency pins on `uv@1`; UTF-8 and absence of an inline
/// `# /// script` header on `uvr@1`).
#[cfg(feature = "cli")]
pub(crate) fn verify_carried_script(
    op_name: &str,
    with: Option<&Value>,
    dir: &Path,
) -> std::result::Result<(), String> {
    let with = with.unwrap_or(&Value::Null);
    match op_name {
        "uv" => {
            let cfg = super::uv::UvConfig::parse(with).map_err(plain_reason)?;
            cfg.validate().map_err(plain_reason)?;
            super::uv::uv_invocation(&cfg, dir).map_err(plain_reason)?;
            Ok(())
        }
        "bun" => {
            let cfg = BunConfig::parse(with).map_err(plain_reason)?;
            cfg.validate().map_err(plain_reason)?;
            cfg.declared().pinned_bytes(dir).map_err(plain_reason)?;
            Ok(())
        }
        "uvr" => {
            let cfg = UvrConfig::parse(with).map_err(plain_reason)?;
            cfg.validate().map_err(plain_reason)?;
            let bytes = cfg.declared().pinned_bytes(dir).map_err(plain_reason)?;
            cfg.with_header(bytes).map_err(plain_reason)?;
            Ok(())
        }
        other => unreachable!("verify_carried_script called for non-script operator '{other}'"),
    }
}

/// Check that a static `script:` path for a carried-script step exists as a regular file
/// resolved from `dir`, when `sha256:` is templated from a runtime list and cannot be
/// hashed yet.
#[cfg(feature = "cli")]
pub(crate) fn verify_script_file_present(
    op_name: &str,
    script: &str,
    dir: &Path,
) -> std::result::Result<(), String> {
    CarriedScript::read_script_file(op_name, script, dir)
        .map(|_| ())
        .map_err(plain_reason)
}

/// A refusal that a retry would only repeat.
fn refused(op: &str, kind: std::io::ErrorKind, why: String) -> Error {
    Error::StepExecution {
        step: op.to_string(),
        source: std::io::Error::new(kind, why),
    }
}

/// Refuse a package named twice: one of the two pins would be dropped without a word.
fn refuse_repeats<'a>(op: &str, names: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in names {
        if !seen.insert(name) {
            return Err(Error::ManifestValidation(format!(
                "{op}: `deps:` names `{name}` twice; keep one"
            )));
        }
    }
    Ok(())
}

/// Refuse a `program` older than the first release that does what the operator relies on.
/// An older one runs the script all the same, without the protection.
fn require_version(
    program: &str,
    oldest: (u64, u64, u64),
    why: &str,
    ctx: &OpContext,
) -> Result<()> {
    let out = run_process(
        program,
        &["--version".to_string()],
        ctx,
        OutputMode::Capture,
        program,
    )?;
    let said = out.stdout.unwrap_or_default();
    if parse_finetype_version(&said).is_some_and(|found| found >= oldest) {
        return Ok(());
    }
    let (major, minor, patch) = oldest;
    Err(refused(
        program,
        std::io::ErrorKind::Unsupported,
        format!(
            "`{program}@1` needs {program} {major}.{minor}.{patch} or later, {why}; \
             `{program} --version` says {:?}",
            said.trim()
        ),
    ))
}

/// A private temporary directory, removed when dropped.
fn scratch(op: &str) -> Result<AnswerDir> {
    AnswerDir::new().ok_or_else(|| {
        refused(
            op,
            std::io::ErrorKind::Other,
            format!(
                "cannot make a temporary directory under {}",
                std::env::temp_dir().display()
            ),
        )
    })
}

fn write_scratch(op: &str, dir: &AnswerDir, name: &str, contents: &[u8]) -> Result<()> {
    dir.write_private_file(name, contents)
        .map(drop)
        .map_err(|e| {
            refused(
                op,
                e.kind(),
                format!("cannot write {name} in {}: {e}", dir.path().display()),
            )
        })
}

// ── bun@1 ───────────────────────────────────────────────────────────────────────────────

/// The first Bun that honours `--no-env-file`. An earlier one ignores the flag and loads
/// the Protocol's `.env` into the script.
const OLDEST_BUN: (u64, u64, u64) = (1, 3, 3);

/// What Bun runs as JavaScript or TypeScript. It picks by the ending, and runs a `.sh`
/// file as a shell script.
const BUN_ENDINGS: [&str; 8] = ["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

pub(super) struct Bun;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct BunConfig {
    /// The script to run, relative to the protocol directory.
    script: String,
    /// The script's SHA-256, lowercase hex.
    sha256: String,
    /// npm packages, each pinned `name@version`.
    #[serde(default)]
    deps: Vec<String>,
    /// Arguments passed to the script, verbatim and in order.
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    produces: Vec<String>,
}

/// The name and version of an npm pin, or why `spec` is not one.
fn npm_pin(spec: &str) -> std::result::Result<(&str, &str), String> {
    let spec = spec.trim();
    // The first character may be a scope's own `@`.
    let at = spec
        .char_indices()
        .skip(1)
        .find(|(_, c)| *c == '@')
        .map(|(at, _)| at)
        .ok_or("it carries no `@version`, so npm's newest is installed on the day it runs")?;
    let (name, version) = (&spec[..at], &spec[at + 1..]);
    let word = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphanumeric())
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    };
    let named = match name.strip_prefix('@') {
        Some(scoped) => scoped
            .split_once('/')
            .is_some_and(|(scope, name)| word(scope) && word(name)),
        None => word(name),
    };
    if !named {
        return Err(format!("`{name}` is not an npm package name"));
    }
    match semver::Version::parse(version) {
        Ok(v) if v.build.is_empty() => Ok((name, version)),
        _ => Err(format!(
            "`{version}` is not one exact version, such as 1.2.3: a range, a tag or an \
             address can install different code later"
        )),
    }
}

impl BunConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("bun: invalid `with:` config: {e}")))
    }

    fn declared(&self) -> CarriedScript<'_> {
        CarriedScript {
            op: "bun",
            script: &self.script,
            sha256: &self.sha256,
            reads: &self.reads,
            produces: &self.produces,
        }
    }

    /// The name the script's copy is written under, or `None` when its ending is not one
    /// Bun runs as JavaScript or TypeScript.
    fn file_name(&self) -> Option<&str> {
        let path = Path::new(self.script.trim());
        let ending = path.extension()?.to_str()?;
        BUN_ENDINGS.contains(&ending).then_some(())?;
        path.file_name()?.to_str()
    }

    fn pins(&self) -> Result<Vec<(&str, &str)>> {
        self.deps
            .iter()
            .map(|dep| {
                npm_pin(dep).map_err(|why| {
                    Error::ManifestValidation(format!(
                        "bun: dependency `{dep}` is not pinned — {why}. Write it as \
                         `name@version`, so this Run and a Run next month install the same \
                         code."
                    ))
                })
            })
            .collect()
    }

    fn validate(&self) -> Result<()> {
        self.declared().validate()?;
        if self.file_name().is_none() {
            return Err(Error::ManifestValidation(format!(
                "bun: `script:` must end in one of .{}, which Bun runs as JavaScript or \
                 TypeScript; got {}",
                BUN_ENDINGS.join(", ."),
                self.script
            )));
        }
        refuse_repeats("bun", self.pins()?.into_iter().map(|(name, _)| name))
    }

    /// The `package.json` that pins the packages.
    fn package_json(&self) -> Result<serde_json::Value> {
        let pins: serde_json::Map<_, _> = self
            .pins()?
            .into_iter()
            .map(|(name, version)| (name.to_string(), json!(version)))
            .collect();
        Ok(json!({ "private": true, "dependencies": pins }))
    }
}

/// Installs what `env`'s `package.json` names, printing nothing but errors.
fn bun_install_args(env: &Path) -> Vec<String> {
    vec![
        "install".to_string(),
        "--cwd".to_string(),
        env.display().to_string(),
        "--silent".to_string(),
    ]
}

/// Runs the script's copy in `env`. Left to itself Bun reads `bunfig.toml` and `.env` from
/// the working directory, which is the Protocol's, and fetches the newest version of any
/// package a script imports and the pins leave out.
fn bun_run_args(env: &Path, file: &str, args: &[String]) -> Vec<String> {
    let mut argv = vec![
        format!("--config={}", env.join("bunfig.toml").display()),
        "--no-env-file".to_string(),
        "--no-install".to_string(),
        "run".to_string(),
        env.join(file).display().to_string(),
    ];
    argv.extend_from_slice(args);
    argv
}

/// What is left of the step's `timeout`, or its timeout error once none is: a script
/// started with no time left could still write its outputs before it was stopped.
fn time_left(timeout: Option<Duration>, spent: Duration) -> Result<Option<Duration>> {
    match timeout.map(|t| t.saturating_sub(spent)) {
        Some(Duration::ZERO) => Err(Error::StepTimeout {
            step: "bun".to_string(),
        }),
        left => Ok(left),
    }
}

impl Operator for Bun {
    fn name(&self) -> &'static str {
        "bun"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = BunConfig::parse(with)?;
        cfg.validate()?;
        Ok(cfg.declared().assets())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = BunConfig::parse(with)?;
        cfg.validate()?;
        let script = cfg.declared().pinned_bytes(ctx.dir)?;
        let file = cfg.file_name().expect("validated above");
        require_version(
            "bun",
            OLDEST_BUN,
            "the first that can keep a Protocol's `.env` out of the script",
            ctx,
        )?;

        let env = scratch("bun")?;
        write_scratch("bun", &env, file, &script)?;
        write_scratch("bun", &env, "bunfig.toml", b"")?;
        write_scratch(
            "bun",
            &env,
            "package.json",
            cfg.package_json()?.to_string().as_bytes(),
        )?;

        // The install and the script share the step's one timeout.
        let started = Instant::now();
        if !cfg.deps.is_empty() {
            let install = bun_install_args(env.path());
            run_process("bun", &install, ctx, OutputMode::Inherit, "bun")?;
        }
        let left = time_left(ctx.timeout, started.elapsed())?;
        let argv = bun_run_args(env.path(), file, &cfg.args);
        run_process_within("bun", &argv, ctx, left, OutputMode::Inherit, "bun")
    }
}

// ── uvr@1 ───────────────────────────────────────────────────────────────────────────────

/// The first uvr that reads versions, and the R to run, from a script's header. An earlier
/// one runs the script with whatever R and packages it finds.
const OLDEST_UVR: (u64, u64, u64) = (0, 4, 8);

/// The line uvr reads as the start of a script's header.
const UVR_HEADER: &str = "# /// script";

pub(super) struct Uvr;

#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(super) struct UvrConfig {
    /// The R script to run, relative to the protocol directory.
    script: String,
    /// The script's SHA-256, lowercase hex.
    sha256: String,
    /// The exact R version, such as `4.5.1`. uvr installs it when it is missing.
    r: String,
    /// CRAN packages, each pinned `package==version`.
    #[serde(default)]
    deps: Vec<String>,
    /// Arguments passed to the script, verbatim and in order.
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    reads: Vec<String>,
    #[serde(default)]
    produces: Vec<String>,
}

fn all_digits(part: &str) -> bool {
    !part.is_empty() && part.chars().all(|c| c.is_ascii_digit())
}

/// The name of a CRAN pin's package, or why `spec` is not a pin.
fn cran_pin(spec: &str) -> std::result::Result<&str, String> {
    let (name, version) = spec
        .trim()
        .split_once("==")
        .ok_or("it carries no `==`, so uvr picks the version on the day it runs")?;
    // CRAN's own rule: letters, digits and dots, at least two, starting with a letter and
    // not ending in a dot.
    let named = name.len() >= 2
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && !name.ends_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '.');
    if !named {
        return Err(format!("`{name}` is not a CRAN package name"));
    }
    let parts: Vec<&str> = version.split(['.', '-']).collect();
    if parts.len() < 2 || !parts.into_iter().all(all_digits) {
        return Err(format!(
            "`{version}` is not one exact version, such as 1.8.9 or 0.22-6"
        ));
    }
    Ok(name)
}

impl UvrConfig {
    pub(super) fn parse(with: &Value) -> Result<Self> {
        serde_yaml::from_value(with.clone())
            .map_err(|e| Error::ManifestValidation(format!("uvr: invalid `with:` config: {e}")))
    }

    fn declared(&self) -> CarriedScript<'_> {
        CarriedScript {
            op: "uvr",
            script: &self.script,
            sha256: &self.sha256,
            reads: &self.reads,
            produces: &self.produces,
        }
    }

    fn validate(&self) -> Result<()> {
        self.declared().validate()?;
        let r = self.r.trim();
        if r.split('.').count() != 3 || !r.split('.').all(all_digits) {
            return Err(Error::ManifestValidation(format!(
                "uvr: `r:` must be one exact R version, such as \"4.5.1\"; got `{r}`"
            )));
        }
        let names = self
            .deps
            .iter()
            .map(|dep| {
                cran_pin(dep).map_err(|why| {
                    Error::ManifestValidation(format!(
                        "uvr: dependency `{dep}` is not pinned — {why}. Write it as \
                         `package==version`, so this Run and a Run next month install the \
                         same code."
                    ))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        refuse_repeats("uvr", names.into_iter())
    }

    /// The script followed by the header that pins R and the packages. It goes last so
    /// the line numbers R reports are the script's own.
    fn with_header(&self, script: Vec<u8>) -> Result<String> {
        let refuse = |why: &str| {
            Err(refused(
                "uvr",
                std::io::ErrorKind::InvalidData,
                format!("the script {} {why}", self.script),
            ))
        };
        // uvr runs a file it cannot read as text without looking for a header.
        let Ok(mut text) = String::from_utf8(script) else {
            return refuse("is not UTF-8 text, which uvr needs to read its pins");
        };
        // Read as uvr reads it: past a byte order mark, ignoring trailing whitespace.
        if text
            .trim_start_matches('\u{feff}')
            .lines()
            .any(|line| line.trim_end() == UVR_HEADER)
        {
            return refuse(
                "carries a `# /// script` header of its own. `uvr@1` takes the pins from the \
                 step, so move the header's R version to `r:` and its packages to `deps:`",
            );
        }
        text.push_str(&format!("\n{UVR_HEADER}\n# r = \"=={}\"\n", self.r.trim()));
        text.push_str("# dependencies = [\n");
        for dep in &self.deps {
            text.push_str(&format!("#   \"{}\",\n", dep.trim()));
        }
        text.push_str("# ]\n# ///\n");
        Ok(text)
    }
}

/// `--unattended` keeps uvr from writing editor or activation files.
fn uvr_run_args(script: &Path, args: &[String]) -> Vec<String> {
    let mut argv = vec![
        "run".to_string(),
        "--unattended".to_string(),
        script.display().to_string(),
        "--".to_string(),
    ];
    argv.extend_from_slice(args);
    argv
}

/// Environment overrides that keep R and uvr from reading `.Rprofile` or `.Renviron`
/// from the Protocol's folder or the user's home directory.
///
/// In script mode uvr 0.4.8+ suppresses both by default (`R_PROFILE_USER=/dev/null`,
/// `R_ENVIRON_USER=""`, `--no-environ`), but:
///
/// * `R CMD INSTALL` inside uvr leaves `R_ENVIRON_USER` untouched, so a `.Renviron` in
///   the Protocol's working directory would be read while building a source package;
/// * uvr 0.4.9 added `UVR_USER_PROFILE` and `UVR_USER_ENVIRON` opt-ins that re-enable
///   user and project startup files when set in the caller's environment.
///
/// Turning both opt-ins off and pointing `R_PROFILE_USER` and `R_ENVIRON_USER` at empty
/// files in the private temporary directory closes both paths, and still keeps R
/// isolated if a future uvr passes those variables through unchanged.
fn uvr_run_env(env: &Path) -> [(&'static str, OsString); 4] {
    [
        ("R_PROFILE_USER", env.join("Rprofile").into_os_string()),
        ("R_ENVIRON_USER", env.join("Renviron").into_os_string()),
        ("UVR_USER_PROFILE", OsString::from("0")),
        ("UVR_USER_ENVIRON", OsString::from("0")),
    ]
}

impl Operator for Uvr {
    fn name(&self) -> &'static str {
        "uvr"
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = UvrConfig::parse(with)?;
        cfg.validate()?;
        Ok(cfg.declared().assets())
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = UvrConfig::parse(with)?;
        cfg.validate()?;
        let script = cfg.with_header(cfg.declared().pinned_bytes(ctx.dir)?)?;
        require_version(
            "uvr",
            OLDEST_UVR,
            "the first that reads pinned versions from a script",
            ctx,
        )?;
        let env = scratch("uvr")?;
        write_scratch("uvr", &env, "script.R", script.as_bytes())?;
        write_scratch("uvr", &env, "Rprofile", b"")?;
        write_scratch("uvr", &env, "Renviron", b"")?;
        let argv = uvr_run_args(&env.path().join("script.R"), &cfg.args);
        let overrides = uvr_run_env(env.path());
        run_process_with_env("uvr", &argv, ctx, &overrides, OutputMode::Inherit, "uvr")
    }
}

/// What a `bun@1` step writes and runs, for the test that holds each operator's schema to
/// what it does.
#[cfg(test)]
pub(super) fn bun_plan(with: &Value, dir: &Path) -> Result<serde_json::Value> {
    let cfg = BunConfig::parse(with)?;
    cfg.validate()?;
    cfg.declared().pinned_bytes(dir)?;
    let env = Path::new("env");
    let file = cfg.file_name().expect("validated above");
    Ok(json!({
        "packages": cfg
            .pins()?
            .iter()
            .map(|(name, version)| format!("{name}@{version}"))
            .collect::<Vec<_>>(),
        "argv": bun_run_args(env, file, &cfg.args),
    }))
}

/// As [`bun_plan`], for `uvr@1`.
#[cfg(test)]
pub(super) fn uvr_plan(with: &Value, dir: &Path) -> Result<serde_json::Value> {
    let cfg = UvrConfig::parse(with)?;
    cfg.validate()?;
    Ok(json!({
        "script": cfg.with_header(cfg.declared().pinned_bytes(dir)?)?,
        "argv": uvr_run_args(Path::new("script.R"), &cfg.args),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ZEROS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

    fn step(extra: &str) -> Value {
        serde_yaml::from_str(&format!(
            "sha256: \"{ZEROS}\"\nreads: [in.csv]\nproduces: [build/]\n{extra}"
        ))
        .unwrap()
    }

    fn bun(extra: &str) -> std::result::Result<OpAssets, String> {
        Bun.assets(&step(extra)).map_err(|e| e.to_string())
    }

    fn uvr(extra: &str) -> std::result::Result<OpAssets, String> {
        Uvr.assets(&step(extra)).map_err(|e| e.to_string())
    }

    #[test]
    fn the_operators_that_run_a_carried_script_are_named() {
        for op in ["uv", "bun", "uvr"] {
            assert!(runs_a_carried_script(op), "{op}");
        }
        assert!(!runs_a_carried_script("splink"));
    }

    #[cfg(feature = "cli")]
    #[test]
    fn verify_carried_script_checks_validation_digest_and_headers_for_all_three_operators() {
        let dir = tempfile::tempdir().unwrap();
        let py = b"print('py')\n";
        let js = b"console.log('js');\n";
        let r = b"cat('r\\n')\n";
        std::fs::write(dir.path().join("s.py"), py).unwrap();
        std::fs::write(dir.path().join("s.ts"), js).unwrap();
        std::fs::write(dir.path().join("s.R"), r).unwrap();

        let py_sha = crate::state::content_hash(py);
        let js_sha = crate::state::content_hash(js);
        let r_sha = crate::state::content_hash(r);

        let uv_good: Value = serde_yaml::from_str(&format!(
            "script: s.py\nsha256: \"{py_sha}\"\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();
        let bun_good: Value = serde_yaml::from_str(&format!(
            "script: s.ts\nsha256: \"{js_sha}\"\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();
        let uvr_good: Value = serde_yaml::from_str(&format!(
            "script: s.R\nsha256: \"{r_sha}\"\nr: \"4.5.1\"\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();

        verify_carried_script("uv", Some(&uv_good), dir.path()).unwrap();
        verify_carried_script("bun", Some(&bun_good), dir.path()).unwrap();
        verify_carried_script("uvr", Some(&uvr_good), dir.path()).unwrap();
        verify_script_file_present("uv", "s.py", dir.path()).unwrap();
        assert!(verify_script_file_present("uv", "missing.py", dir.path()).is_err());

        // Validation errors are refused for each operator (not just parse/digest errors).
        let uv_bad_dep: Value = serde_yaml::from_str(&format!(
            "script: s.py\nsha256: \"{py_sha}\"\ndeps: [requests]\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();
        assert!(
            verify_carried_script("uv", Some(&uv_bad_dep), dir.path())
                .unwrap_err()
                .contains("not pinned")
        );

        let bun_bad_ext: Value = serde_yaml::from_str(&format!(
            "script: s.py\nsha256: \"{py_sha}\"\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();
        assert!(
            verify_carried_script("bun", Some(&bun_bad_ext), dir.path())
                .unwrap_err()
                .contains("JavaScript or TypeScript")
        );

        let uvr_bad_r: Value = serde_yaml::from_str(&format!(
            "script: s.R\nsha256: \"{r_sha}\"\nr: \"4.5\"\nreads: [in.csv]\nproduces: [out.csv]\n"
        ))
        .unwrap();
        assert!(
            verify_carried_script("uvr", Some(&uvr_bad_r), dir.path())
                .unwrap_err()
                .contains("one exact R version")
        );

        // plain_reason strips the StepExecution wrapper and keeps ManifestValidation text.
        let step_err = refused("uv", std::io::ErrorKind::InvalidData, "inner msg".into());
        assert_eq!(plain_reason(step_err), "inner msg");
        let val_err = Error::ManifestValidation("bad cfg".into());
        assert!(plain_reason(val_err).contains("bad cfg"));
    }

    #[test]
    fn a_full_step_is_accepted_and_declares_its_assets() {
        use crate::asset_kind::AssetKind;
        for assets in [
            bun("script: s.ts\ndeps: [is-odd@3.0.1]").unwrap(),
            uvr("script: s.R\nr: 4.5.1\ndeps: [jsonlite==1.8.9]").unwrap(),
        ] {
            assert_eq!(assets.reads, ["in.csv"]);
            assert_eq!(assets.produces, ["build/"]);
            assert_eq!(assets.kinds["build/"], AssetKind::Directory);
        }
    }

    #[test]
    fn npm_pins_are_one_exact_version() {
        for (spec, pin) in [
            ("is-odd@3.0.1", ("is-odd", "3.0.1")),
            (
                " @duckdb/node-api@1.4.0-r.1 ",
                ("@duckdb/node-api", "1.4.0-r.1"),
            ),
            ("JSONStream@1.3.5", ("JSONStream", "1.3.5")),
        ] {
            assert_eq!(npm_pin(spec), Ok(pin), "{spec}");
        }
        for (spec, why) in [
            ("", "no `@version`"),
            ("is-odd", "no `@version`"),
            ("@scope/name", "no `@version`"),
            ("@scope@1.0.0", "not an npm package name"),
            ("@/name@1.0.0", "not an npm package name"),
            ("@scope/@1.0.0", "not an npm package name"),
            ("../x@1.0.0", "not an npm package name"),
            ("a b@1.0.0", "not an npm package name"),
            ("is-odd@", "not one exact version"),
            ("is-odd@latest", "not one exact version"),
            ("is-odd@^3.0.1", "not one exact version"),
            ("is-odd@3.0", "not one exact version"),
            ("is-odd@3.x", "not one exact version"),
            ("is-odd@3.0.1+build", "not one exact version"),
            ("is-odd@npm:is-even@1.0.0", "not one exact version"),
            (
                "is-odd@https://example.invalid/x.tgz",
                "not one exact version",
            ),
        ] {
            let said = npm_pin(spec).expect_err(spec);
            assert!(said.contains(why), "`{spec}`: {said}");
            let err = bun(&format!("script: s.ts\ndeps: [\"{spec}\"]")).expect_err(spec);
            assert!(err.contains(why) && err.contains("name@version"), "{err}");
        }
    }

    #[test]
    fn cran_pins_are_one_exact_version() {
        for (spec, name) in [
            ("jsonlite==1.8.9", "jsonlite"),
            (" data.table==1.17.8 ", "data.table"),
            ("lattice==0.22-6", "lattice"),
            ("R6==2.6", "R6"),
        ] {
            assert_eq!(cran_pin(spec), Ok(name), "{spec}");
        }
        for (spec, why) in [
            ("", "no `==`"),
            ("jsonlite", "no `==`"),
            ("jsonlite>=1.8", "no `==`"),
            ("user/repo@v1", "no `==`"),
            ("x==1.0", "not a CRAN package name"),
            ("6R==1.0", "not a CRAN package name"),
            ("a.==1.0", "not a CRAN package name"),
            ("a\\\"b==1.0", "not a CRAN package name"),
            ("jsonlite ==1.8.9", "not a CRAN package name"),
            ("jsonlite==", "not one exact version"),
            ("jsonlite==1", "not one exact version"),
            ("jsonlite==1.8.*", "not one exact version"),
            ("jsonlite==1.8.", "not one exact version"),
            ("jsonlite==1.8.9,<2", "not one exact version"),
            ("limma==3.60.0 (bioc)", "not one exact version"),
        ] {
            let err = uvr(&format!("script: s.R\nr: 4.5.1\ndeps: [\"{spec}\"]")).expect_err(spec);
            assert!(err.contains(why), "`{spec}`: {err}");
            assert!(err.contains("package==version"), "{err}");
        }
    }

    #[test]
    fn a_package_named_twice_is_refused() {
        let err = bun("script: s.ts\ndeps: [is-odd@3.0.1, is-odd@3.0.0]").unwrap_err();
        assert!(err.contains("names `is-odd` twice"), "{err}");
        let err = uvr("script: s.R\nr: 4.5.1\ndeps: [R6==2.6.1, R6==2.6.1]").unwrap_err();
        assert!(err.contains("names `R6` twice"), "{err}");
    }

    #[test]
    fn r_is_one_exact_version() {
        for r in ["\"4.5\"", "\">=4.5.1\"", "4.5.x", "4.5.1.2", "\"\"", "4..1"] {
            let err = uvr(&format!("script: s.R\nr: {r}")).unwrap_err();
            assert!(err.contains("one exact R version"), "{r}: {err}");
        }
        assert!(
            uvr("script: s.R")
                .unwrap_err()
                .contains("missing field `r`")
        );
    }

    #[test]
    fn bun_runs_only_javascript_and_typescript_endings() {
        for ending in BUN_ENDINGS {
            assert!(bun(&format!("script: src/s.{ending}")).is_ok(), "{ending}");
        }
        for script in ["s.sh", "s.json", "s", ".ts", "s.TS"] {
            let err = bun(&format!("script: {script}")).unwrap_err();
            assert!(err.contains("must end in one of .js,"), "{script}: {err}");
        }
    }

    /// Each checked in `run` too, for a caller that skips manifest validation.
    #[test]
    fn shared_checks_name_the_operator() {
        for (from, to, why) in [
            (
                "reads: [in.csv]",
                "reads: [\" \"]",
                "`reads:` declares nothing",
            ),
            (
                "produces: [build/]",
                "produces: []",
                "`produces:` declares nothing",
            ),
            (ZEROS, "abc", "`sha256:` must be 64 hex characters"),
            ("script: s", "script: \" \" #", "`script:` is blank"),
        ] {
            for (op, name, rest) in [
                (&Bun as &dyn Operator, "bun", "script: s.ts"),
                (&Uvr as &dyn Operator, "uvr", "script: s.R\nr: 4.5.1"),
            ] {
                let base =
                    format!("{rest}\nsha256: \"{ZEROS}\"\nreads: [in.csv]\nproduces: [build/]\n");
                let with = serde_yaml::from_str(&base.replacen(from, to, 1)).unwrap();
                let err = op.assets(&with).unwrap_err().to_string();
                assert!(err.contains(&format!("{name}: {why}")), "{err}");
            }
        }
    }

    #[test]
    fn bun_reads_nothing_from_the_protocols_folder_but_the_script() {
        assert_eq!(
            bun_run_args(Path::new("/env"), "s.ts", &["--x".into(), "y".into()]),
            [
                "--config=/env/bunfig.toml",
                "--no-env-file",
                "--no-install",
                "run",
                "/env/s.ts",
                "--x",
                "y"
            ]
        );
        assert_eq!(
            bun_install_args(Path::new("/env")),
            ["install", "--cwd", "/env", "--silent"]
        );
        let cfg =
            BunConfig::parse(&step("script: s.ts\ndeps: [is-odd@3.0.1, \"@a/b@1.0.0\"]")).unwrap();
        assert_eq!(
            cfg.package_json().unwrap(),
            json!({"private": true, "dependencies": {"is-odd": "3.0.1", "@a/b": "1.0.0"}})
        );
    }

    #[test]
    fn a_script_is_not_started_once_the_install_has_used_the_timeout() {
        let secs = Duration::from_secs;
        assert_eq!(time_left(None, secs(9)).unwrap(), None);
        assert_eq!(time_left(Some(secs(5)), secs(2)).unwrap(), Some(secs(3)));
        for spent in [5, 6] {
            let err = time_left(Some(secs(5)), secs(spent)).unwrap_err();
            assert!(matches!(err, Error::StepTimeout { .. }), "{err}");
        }
    }

    #[test]
    fn the_uvr_header_follows_the_script() {
        let cfg = UvrConfig::parse(&step(
            "script: s.R\nr: \" 4.5.1 \"\ndeps: [\" R6==2.6.1 \", jsonlite==1.8.9]",
        ))
        .unwrap();
        // No newline at the end of the script, so the header starts its own line.
        assert_eq!(
            cfg.with_header(b"print(1)".to_vec()).unwrap(),
            "print(1)\n# /// script\n# r = \"==4.5.1\"\n# dependencies = [\n#   \"R6==2.6.1\",\n\
             #   \"jsonlite==1.8.9\",\n# ]\n# ///\n"
        );
        assert_eq!(
            uvr_run_args(Path::new("/env/script.R"), &["--x".into()]),
            ["run", "--unattended", "/env/script.R", "--", "--x"]
        );
    }

    #[test]
    fn uvr_reads_nothing_from_the_protocols_folder_but_the_script() {
        let env = Path::new("/env");
        assert_eq!(
            uvr_run_env(env),
            [
                ("R_PROFILE_USER", env.join("Rprofile").into_os_string()),
                ("R_ENVIRON_USER", env.join("Renviron").into_os_string()),
                ("UVR_USER_PROFILE", OsString::from("0")),
                ("UVR_USER_ENVIRON", OsString::from("0")),
            ]
        );
    }

    #[test]
    fn an_r_script_uvr_would_read_otherwise_is_refused() {
        let cfg = UvrConfig::parse(&step("script: s.R\nr: 4.5.1")).unwrap();
        for own in [
            "x <- 1\n# /// script\n# dependencies = [\"R6\"]\n# ///\n",
            "\u{feff}# /// script  \r\n",
        ] {
            let err = cfg.with_header(own.into()).unwrap_err().to_string();
            assert!(err.contains("header of its own"), "{err}");
        }
        assert!(cfg.with_header(b"# see # /// script\n".to_vec()).is_ok());
        let err = cfg.with_header(vec![b'#', 0xe9]).unwrap_err().to_string();
        assert!(err.contains("not UTF-8"), "{err}");
    }
}

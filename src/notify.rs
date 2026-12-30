//! Telling the analyst how a run went: the run's status (`pass`, `warn` or `fail`), the
//! list of warnings and failures printed when `arc run` ends, and the `notify:` webhook.
//!
//! The webhook posts a thin, versioned payload with no data rows, signed with the Standard
//! Webhooks scheme when a secret is set. Its URL is a credential: it is read from the
//! environment and never printed, recorded or put in an error. Delivery never changes the
//! run's outcome; whether it was delivered is recorded in the run log's `run.notify`.

use std::io::Write;

use serde::Serialize;

#[cfg(feature = "http-fetch")]
use crate::contract::NotifyDelivery;
use crate::contract::{CheckSection, ChecksSummary, Contract};
use crate::manifest::NotifyOn;

/// The payload's version tag.
pub(crate) const PAYLOAD_VERSION: &str = "v1";

/// How many rows of a check's sample the end of `arc run` prints.
const PRINTED_SAMPLE_ROWS: usize = 5;

/// The status as `ARC_CHECKS_STATUS` and the payload give it.
pub(crate) fn status_word(status: NotifyOn) -> &'static str {
    match status {
        NotifyOn::Pass => "passed",
        NotifyOn::Warn => "warned",
        NotifyOn::Fail => "failed",
    }
}

/// A run's status: `fail` for any outcome but `success`, else `warn` when a check warned,
/// else `pass`.
pub(crate) fn status(outcome: &str, checks: &ChecksSummary) -> NotifyOn {
    if outcome != "success" || checks.failed > 0 {
        NotifyOn::Fail
    } else if checks.warned > 0 {
        NotifyOn::Warn
    } else {
        NotifyOn::Pass
    }
}

/// The checks that warned or failed, in step order.
pub(crate) fn flagged_checks(contract: &Contract) -> Vec<CheckSection> {
    crate::contract::all_checks(contract)
        .into_iter()
        .filter(|check| !check.success)
        .collect()
}

/// Write the end-of-run list of every check that warned or failed: its name, its risk line,
/// its row count and its first rows. Writes nothing when none did.
pub(crate) fn write_flagged(out: &mut impl Write, contract: &Contract) -> std::io::Result<()> {
    let flagged = flagged_checks(contract);
    if flagged.is_empty() {
        return Ok(());
    }
    let summary = contract.run.checks;
    if summary.not_run > 0 {
        writeln!(
            out,
            "\nChecks: {} passed, {} warned, {} failed, {} not run",
            summary.passed, summary.warned, summary.failed, summary.not_run
        )?;
    } else {
        writeln!(
            out,
            "\nChecks: {} passed, {} warned, {} failed",
            summary.passed, summary.warned, summary.failed
        )?;
    }
    for check in &flagged {
        write_check(out, check, PRINTED_SAMPLE_ROWS)?;
    }
    Ok(())
}

/// One check as `arc run` and `arc runs show --checks` print it: a heading naming what
/// happened, its risk, and up to `rows` of its sample under its column names.
pub(crate) fn write_check(
    out: &mut impl Write,
    check: &CheckSection,
    rows: usize,
) -> std::io::Result<()> {
    let what = if check.success {
        "passed".to_string()
    } else if let Some(error) = &check.error {
        format!("did not run: {error}")
    } else {
        let label = if check.severity == "warn" {
            "warned"
        } else {
            "failed"
        };
        let noun = if check.rows_returned == 1 {
            "row"
        } else {
            "rows"
        };
        format!("{label}, {} {noun}", check.rows_returned)
    };
    writeln!(out, "  {} ({}): {what}", check.name, check.severity)?;
    writeln!(out, "    risk: {}", check.risk)?;
    if check.sample.is_empty() || rows == 0 {
        return Ok(());
    }
    writeln!(out, "    {}", check.sample_columns.join(" | "))?;
    for row in check.sample.iter().take(rows) {
        let cells: Vec<&str> = row
            .iter()
            .map(|cell| cell.as_deref().unwrap_or("NULL"))
            .collect();
        writeln!(out, "    {}", cells.join(" | "))?;
    }
    let shown = check.sample.len().min(rows) as u64;
    if check.rows_returned > shown {
        writeln!(out, "    … {} more", check.rows_returned - shown)?;
    }
    Ok(())
}

/// A run's checks and measures as `arc runs show --checks` and the `run_checks` MCP tool
/// give them: the run, its outcome and check counts, every check with its sample, every
/// measure under the step that took it, and how the webhook went.
pub(crate) fn checks_json(contract: &Contract) -> serde_json::Value {
    let checks = crate::contract::all_checks(contract);
    let measures: serde_json::Map<String, serde_json::Value> = contract
        .steps
        .iter()
        .filter_map(|step| {
            step.measure
                .as_ref()
                .map(|m| (step.name.clone(), serde_json::json!(m.values)))
        })
        .collect();
    let mut body = serde_json::json!({
        "run_id": contract.run.run_id,
        "protocol": contract.run.protocol.name,
        "outcome": contract.run.outcome,
        "status": status_word(status(&contract.run.outcome, &contract.run.checks)),
        "started_at": contract.run.started_at,
        "finished_at": contract.run.finished_at,
        "checks_summary": contract.run.checks,
        "checks": checks,
        "measures": measures,
        "notify": contract.run.notify,
    });
    if let Some(target) = &contract.run.target {
        body["target"] = serde_json::json!(target);
    }
    body
}

/// Write a run as `arc runs show` prints it: its id, Protocol, outcome, times, check counts
/// and webhook; with `checks`, every check with all its sample rows, then every measure.
pub(crate) fn write_run(
    out: &mut impl Write,
    contract: &Contract,
    checks: bool,
) -> std::io::Result<()> {
    let run = &contract.run;
    writeln!(out, "run       {}", run.run_id)?;
    writeln!(out, "protocol  {}", run.protocol.name)?;
    if let Some(target) = &run.target {
        writeln!(out, "target    {target}")?;
    }
    writeln!(
        out,
        "outcome   {} ({})",
        run.outcome,
        status_word(status(&run.outcome, &run.checks))
    )?;
    let when = |t: &Option<String>| t.clone().unwrap_or_else(|| "-".to_string());
    writeln!(out, "started   {}", when(&run.started_at))?;
    writeln!(out, "finished  {}", when(&run.finished_at))?;
    if run.checks.not_run > 0 {
        writeln!(
            out,
            "checks    {} passed, {} warned, {} failed, {} not run",
            run.checks.passed, run.checks.warned, run.checks.failed, run.checks.not_run
        )?;
    } else {
        writeln!(
            out,
            "checks    {} passed, {} warned, {} failed",
            run.checks.passed, run.checks.warned, run.checks.failed
        )?;
    }
    if let Some(notify) = &run.notify {
        let answer = notify
            .status
            .map(|code| format!(", answered {code}"))
            .unwrap_or_default();
        let how = if notify.delivered {
            "delivered".to_string()
        } else {
            format!(
                "not delivered: {}",
                notify.error.as_deref().unwrap_or("no reason recorded")
            )
        };
        let attempts = match notify.attempts {
            1 => "1 attempt".to_string(),
            n => format!("{n} attempts"),
        };
        writeln!(out, "notify    {how} ({attempts}{answer})")?;
    }
    if !checks {
        return Ok(());
    }
    let sections = crate::contract::all_checks(contract);
    if !sections.is_empty() {
        writeln!(out, "\nChecks:")?;
        for check in &sections {
            write_check(out, check, usize::MAX)?;
        }
    }
    let measured: Vec<_> = contract
        .steps
        .iter()
        .filter_map(|step| step.measure.as_ref().map(|m| (&step.name, m)))
        .collect();
    if !measured.is_empty() {
        writeln!(out, "\nMeasures:")?;
        for (step, measure) in measured {
            writeln!(out, "  {step}")?;
            for (name, value) in &measure.values {
                let value = value.map_or_else(|| "NULL".to_string(), |v| v.to_string());
                writeln!(out, "    {name} = {value}")?;
            }
        }
    }
    Ok(())
}

/// The webhook's v1 payload. No data rows: a check is named with its severity, risk and
/// row count only.
#[derive(Debug, Serialize)]
pub(crate) struct Payload<'a> {
    pub version: &'static str,
    pub run_id: &'a str,
    pub protocol: &'a str,
    pub outcome: &'a str,
    pub checks: ChecksSummary,
    pub failed_checks: Vec<FlaggedCheck>,
    /// The published run log's address, when the run published one.
    pub log: Option<&'a str>,
    /// The target the run was on; left out for a run on none, so its body is unchanged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<&'a str>,
}

/// A check that warned or failed, as the payload names it.
#[derive(Debug, Serialize)]
pub(crate) struct FlaggedCheck {
    pub name: String,
    pub severity: String,
    pub risk: String,
    pub rows_returned: u64,
}

/// The payload for `contract`, naming `log` as the published run log's address.
pub(crate) fn payload<'a>(contract: &'a Contract, log: Option<&'a str>) -> Payload<'a> {
    Payload {
        version: PAYLOAD_VERSION,
        run_id: &contract.run.run_id,
        protocol: &contract.run.protocol.name,
        outcome: &contract.run.outcome,
        checks: contract.run.checks,
        failed_checks: flagged_checks(contract)
            .into_iter()
            .map(|check| FlaggedCheck {
                name: check.name,
                severity: check.severity,
                risk: check.risk,
                rows_returned: check.rows_returned,
            })
            .collect(),
        log,
        target: contract.run.target.as_deref(),
    }
}

/// HMAC-SHA256 (RFC 2104) of `message` under `key`.
pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let pad = |byte: u8| block.map(|k| k ^ byte);
    let inner = Sha256::new()
        .chain_update(pad(0x36))
        .chain_update(message)
        .finalize();
    Sha256::new()
        .chain_update(pad(0x5c))
        .chain_update(inner)
        .finalize()
        .into()
}

/// The Standard Webhooks `webhook-signature` value, `v1,<base64>`: HMAC-SHA256 over
/// `<id>.<timestamp>.<body>`, keyed by the secret's bytes. The secret is base64, with or
/// without the `whsec_` prefix the scheme's libraries write. A secret that is not base64
/// is refused without repeating it.
pub(crate) fn sign(
    secret: &str,
    id: &str,
    timestamp: u64,
    body: &[u8],
) -> std::result::Result<String, String> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    let encoded = secret.strip_prefix("whsec_").unwrap_or(secret);
    let key = STANDARD
        .decode(encoded)
        .ok()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| {
            "the signing secret is not a Standard Webhooks secret (`whsec_` followed by \
             base64), so nothing was sent"
                .to_string()
        })?;
    let mut message = format!("{id}.{timestamp}.").into_bytes();
    message.extend_from_slice(body);
    Ok(format!(
        "v1,{}",
        STANDARD.encode(hmac_sha256(&key, &message))
    ))
}

/// How a delivery is attempted: each request's timeout, the attempts in all, and the pause
/// before each retry.
#[derive(Debug, Clone)]
pub(crate) struct Policy {
    pub timeout: std::time::Duration,
    pub attempts: u32,
    pub backoff: Vec<std::time::Duration>,
    /// Refuse a receiver whose host resolves to an address no public post should reach
    /// (see [`public_address`]). The hosted runner asks for this through
    /// [`PUBLIC_ONLY_ENV`]; on a laptop arc posts wherever the URL says.
    pub public_only: bool,
}

/// The variable that, set to `1`, makes the webhook refuse private, loopback, link-local
/// and cloud-metadata addresses, judged on the addresses its host resolves to.
pub(crate) const PUBLIC_ONLY_ENV: &str = "ARC_NOTIFY_PUBLIC_ONLY";

/// Why a receiver was refused under [`Policy::public_only`]. Names no address.
#[cfg(feature = "http-fetch")]
const REFUSED_ADDRESS: &str = "the receiver's address is private, loopback, link-local or a cloud metadata address, which this run may not post to";

/// Whether `ip` is an address a hosted run may post a webhook to: not unspecified,
/// loopback, private (RFC 1918, IPv6 unique local), shared (RFC 6598, which holds a cloud
/// metadata address), link-local (which holds the usual one, `169.254.169.254`), an IETF
/// protocol assignment, benchmarking, multicast, reserved or broadcast, nor Azure's
/// metadata address `168.63.129.16`. An IPv4 address mapped or translated into IPv6 is
/// judged as that IPv4 address.
pub(crate) fn public_address(ip: std::net::IpAddr) -> bool {
    use std::net::{IpAddr, Ipv4Addr};
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            !(v4.is_unspecified()
                || v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_multicast()
                || v4.is_broadcast()
                || a == 0
                || a >= 240
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                || v4 == Ipv4Addr::new(168, 63, 129, 16))
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return public_address(IpAddr::V4(v4));
            }
            let segments = v6.segments();
            // NAT64's well-known prefix, 64:ff9b::/96, carries an IPv4 address.
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [.., hi, lo] = segments;
                let v4 = Ipv4Addr::new((hi >> 8) as u8, hi as u8, (lo >> 8) as u8, lo as u8);
                return public_address(IpAddr::V4(v4));
            }
            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                // IPv4-compatible addresses, ::/96, long deprecated.
                || segments[..6] == [0; 6])
        }
    }
}

/// Resolves a receiver's host as the system does, and refuses it when any address it
/// resolves to is not [`public_address`]. ureq connects only to the addresses a resolver
/// returns, so the addresses checked are the addresses connected to: a name cannot
/// resolve to a public address for the check and a private one for the connection.
/// `refused` records that a refusal happened, since ureq reports a resolver's error as a
/// failed lookup.
#[cfg(feature = "http-fetch")]
struct PublicOnly {
    refused: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(feature = "http-fetch")]
impl ureq::Resolver for PublicOnly {
    fn resolve(&self, netloc: &str) -> std::io::Result<Vec<std::net::SocketAddr>> {
        let addresses: Vec<_> = std::net::ToSocketAddrs::to_socket_addrs(netloc)?.collect();
        if addresses.iter().all(|a| public_address(a.ip())) {
            Ok(addresses)
        } else {
            self.refused
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                REFUSED_ADDRESS,
            ))
        }
    }
}

impl Default for Policy {
    /// About ten seconds a request, three attempts, one and then two seconds apart.
    fn default() -> Self {
        Policy {
            timeout: std::time::Duration::from_secs(10),
            attempts: 3,
            backoff: vec![
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(2),
            ],
            public_only: false,
        }
    }
}

/// Post `body` to `url`, signed with `secret` when one is given, and say how it went. A
/// 2xx answer is delivered. A 429 or 5xx answer is retried as `policy` says; any other
/// answer, a redirect included (none is followed), and a failure to connect or a timeout,
/// are not. Nothing returned names the URL.
#[cfg(feature = "http-fetch")]
pub(crate) fn deliver(
    url: &str,
    secret: Option<&str>,
    id: &str,
    body: &[u8],
    policy: &Policy,
) -> NotifyDelivery {
    let mut delivery = NotifyDelivery {
        delivered: false,
        attempts: 0,
        status: None,
        error: None,
    };
    let refused = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut builder = ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(policy.timeout)
        .user_agent(&crate::user_agent::naming_caller(concat!(
            "arc/",
            env!("CARGO_PKG_VERSION")
        )));
    if policy.public_only {
        builder = builder.resolver(PublicOnly {
            refused: refused.clone(),
        });
    }
    let agent = builder.build();
    for attempt in 0..policy.attempts.max(1) {
        if attempt > 0 {
            let pause = policy
                .backoff
                .get(attempt as usize - 1)
                .or(policy.backoff.last())
                .copied()
                .unwrap_or_default();
            std::thread::sleep(pause);
        }
        delivery.attempts = attempt + 1;
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut request = agent
            .post(url)
            .set("content-type", "application/json")
            .set("webhook-id", id)
            .set("webhook-timestamp", &timestamp.to_string());
        if let Some(secret) = secret {
            match sign(secret, id, timestamp, body) {
                Ok(signature) => request = request.set("webhook-signature", &signature),
                Err(e) => {
                    delivery.attempts = 0;
                    delivery.error = Some(e);
                    return delivery;
                }
            }
        }
        let (code, retry) = match request.send_bytes(body) {
            Ok(response) => (response.status(), false),
            Err(ureq::Error::Status(code, _)) => (code, code == 429 || code >= 500),
            Err(ureq::Error::Transport(transport)) => {
                delivery.status = None;
                if refused.load(std::sync::atomic::Ordering::SeqCst) {
                    // Nothing was sent, so nothing counts as an attempt.
                    delivery.attempts = 0;
                    delivery.error = Some(REFUSED_ADDRESS.to_string());
                } else {
                    delivery.error = Some(transport_failure(&transport, policy));
                }
                return delivery;
            }
        };
        delivery.status = Some(code);
        if (200..300).contains(&code) {
            delivery.delivered = true;
            delivery.error = None;
            return delivery;
        }
        delivery.error = Some(if (300..400).contains(&code) {
            format!("the receiver answered {code}, a redirect, which arc does not follow")
        } else {
            format!("the receiver answered {code}")
        });
        if !retry {
            return delivery;
        }
    }
    delivery
}

/// What went wrong with a request that got no answer, in words that cannot name the URL:
/// ureq's own message for a transport error quotes it.
#[cfg(feature = "http-fetch")]
fn transport_failure(transport: &ureq::Transport, policy: &Policy) -> String {
    let timed_out = std::error::Error::source(transport)
        .and_then(|e| e.downcast_ref::<std::io::Error>())
        .is_some_and(|e| {
            matches!(
                e.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            )
        });
    if timed_out {
        format!(
            "the receiver did not answer within {} s",
            policy.timeout.as_secs_f64()
        )
    } else {
        format!("the request could not be sent ({})", transport.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231() {
        // Test case 2.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than the block.
        assert_eq!(
            hex(&hmac_sha256(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            )),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn the_signature_matches_the_standard_webhooks_example() {
        // The example in the Standard Webhooks specification.
        let signature = sign(
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            1614265330,
            br#"{"test": 2432232314}"#,
        )
        .unwrap();
        assert_eq!(signature, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }

    #[test]
    fn a_secret_that_is_not_base64_is_refused_without_repeating_it() {
        let err = sign("whsec_not base64!", "id", 1, b"{}").unwrap_err();
        assert!(!err.contains("not base64!"), "{err}");
    }

    #[test]
    fn a_run_is_pass_warn_or_fail() {
        let checks = |passed, warned, failed| ChecksSummary {
            passed,
            warned,
            failed,
            not_run: 0,
        };
        assert_eq!(status("success", &checks(2, 0, 0)), NotifyOn::Pass);
        assert_eq!(status("success", &checks(2, 1, 0)), NotifyOn::Warn);
        assert_eq!(status("error", &checks(2, 1, 0)), NotifyOn::Fail);
        assert_eq!(status("partial", &checks(0, 0, 0)), NotifyOn::Fail);
        assert_eq!(status("partial", &checks(0, 0, 1)), NotifyOn::Fail);
    }

    #[test]
    fn public_address_refuses_private_link_local_and_metadata_addresses() {
        let refused = [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.170.2",
            "100.64.0.1",
            "100.100.100.200",
            "168.63.129.16",
            "192.0.0.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "ff02::1",
            "::ffff:169.254.169.254",
            "::ffff:10.1.2.3",
            "64:ff9b::a9fe:a9fe",
            "::7f00:1",
        ];
        for ip in refused {
            assert!(
                !public_address(ip.parse().unwrap()),
                "{ip} should be refused"
            );
        }
        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "169.253.0.1",
            "2606:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::808:808",
        ];
        for ip in allowed {
            assert!(
                public_address(ip.parse().unwrap()),
                "{ip} should be allowed"
            );
        }
    }

    #[test]
    fn notify_surfaces_child_flagged_checks_with_step_prefix_everywhere() {
        use crate::contract::{
            CONTRACT_VERSION, ChildRunInfo, EngineInfo, IoInfo, Narrative, ProtocolInfo, RunInfo,
            StatusInfo, StepEntry, StepKind,
        };

        let make_check =
            |name: &str, success: bool, severity: &str, risk: &str, rows: u64| CheckSection {
                name: name.to_string(),
                risk: risk.to_string(),
                severity: severity.to_string(),
                success,
                rows_returned: rows,
                sample: if success {
                    Vec::new()
                } else {
                    vec![vec![Some("bad_val".to_string())]]
                },
                sample_columns: if success {
                    Vec::new()
                } else {
                    vec!["col".to_string()]
                },
                error: None,
                item: None,
            };
        let make_step = |name: &str,
                         kind: StepKind,
                         state: &str,
                         check: Option<CheckSection>,
                         child_run: Option<ChildRunInfo>| StepEntry {
            name: name.to_string(),
            kind,
            op_ref: None,
            resolved_with: None,
            sql: None,
            status: StatusInfo {
                state: state.to_string(),
                skip_reason: None,
                error: None,
            },
            attempts: if state == "skipped" { 0 } else { 1 },
            start_sec: None,
            duration_sec: None,
            retry: None,
            timeout_sec: None,
            io: IoInfo::default(),
            ingress_meta: None,
            report: None,
            narrative: Narrative::default(),
            check,
            measure: None,
            packs: Vec::new(),
            connection: None,
            child_run,
            block: None,
            block_info: None,
            notes: Vec::new(),
        };

        let child_warn = make_check("warn_dates", false, "warn", "stale child dates", 3);
        let child_fail = make_check("fail_keys", false, "error", "duplicate child keys", 7);
        let child_info = ChildRunInfo {
            protocol: "../child".to_string(),
            protocol_name: "child".to_string(),
            revision: None,
            source_hash: "h".to_string(),
            run_id: "r_child".to_string(),
            log_path: "build/.arcform/subflows/sub-1/work/build/.arcform/runs/r_child.json"
                .to_string(),
            outcome: "error".to_string(),
            checks: ChecksSummary {
                passed: 1,
                warned: 1,
                failed: 1,
                not_run: 0,
            },
            flagged_checks: vec![child_warn, child_fail],
            failed_step: Some("fail_keys".to_string()),
        };

        let contract = Contract {
            contract_version: CONTRACT_VERSION.to_string(),
            run: RunInfo {
                run_id: "r_parent".to_string(),
                attempt_id: "r_parent".to_string(),
                protocol: ProtocolInfo {
                    name: "parent".to_string(),
                    manifest_sha256: None,
                    dir: ".".to_string(),
                    possible_copies: Vec::new(),
                    git: None,
                    reference: None,
                },
                engine: EngineInfo {
                    arc: "0.3.0".to_string(),
                    arc_git: None,
                    duckdb: None,
                    duckdb_cli: None,
                    platform: None,
                    extensions: None,
                    skipped_installs: Vec::new(),
                    extensions_unreported: Vec::new(),
                    connections: Vec::new(),
                },
                params: Vec::new(),
                target: None,
                started_at: Some("2026-12-15T00:00:00Z".to_string()),
                finished_at: Some("2026-12-15T00:00:05Z".to_string()),
                outcome: "partial".to_string(),
                error: None,
                checks: ChecksSummary {
                    passed: 2,
                    warned: 2,
                    failed: 1,
                    not_run: 0,
                },
                notify: None,
            },
            assets: Vec::new(),
            steps: vec![
                make_step(
                    "parent_pass",
                    StepKind::Check,
                    "success",
                    Some(make_check("parent_pass", true, "error", "pass risk", 0)),
                    None,
                ),
                make_step(
                    "parent_warn",
                    StepKind::Check,
                    "success",
                    Some(make_check(
                        "parent_warn",
                        false,
                        "warn",
                        "parent warn risk",
                        5,
                    )),
                    None,
                ),
                make_step("sub_step", StepKind::Op, "failed", None, Some(child_info)),
                make_step("skipped_sub", StepKind::Op, "skipped", None, None),
            ],
            outputs: Vec::new(),
        };

        // 1. write_flagged includes parent_warn and prefixed child checks, never parent_pass.
        let mut flagged_buf = Vec::new();
        write_flagged(&mut flagged_buf, &contract).unwrap();
        let flagged_text = String::from_utf8(flagged_buf).unwrap();
        assert!(
            flagged_text.contains("Checks: 2 passed, 2 warned, 1 failed"),
            "{flagged_text}"
        );
        assert!(!flagged_text.contains("parent_pass"), "{flagged_text}");
        for expected in [
            "parent_warn (warn): warned, 5 rows",
            "risk: parent warn risk",
            "sub_step/warn_dates (warn): warned, 3 rows",
            "risk: stale child dates",
            "sub_step/fail_keys (error): failed, 7 rows",
            "risk: duplicate child keys",
        ] {
            assert!(
                flagged_text.contains(expected),
                "missing '{expected}' in write_flagged:\n{flagged_text}"
            );
        }

        // 2. write_run(..., true) prints folded summary and all top-level + flagged child checks.
        let mut run_buf = Vec::new();
        write_run(&mut run_buf, &contract, true).unwrap();
        let run_text = String::from_utf8(run_buf).unwrap();
        assert!(
            run_text.contains("checks    2 passed, 2 warned, 1 failed"),
            "{run_text}"
        );
        for expected in [
            "parent_pass (error): passed",
            "parent_warn (warn): warned, 5 rows",
            "sub_step/warn_dates (warn): warned, 3 rows",
            "risk: stale child dates",
            "sub_step/fail_keys (error): failed, 7 rows",
            "risk: duplicate child keys",
        ] {
            assert!(
                run_text.contains(expected),
                "missing '{expected}' in write_run:\n{run_text}"
            );
        }

        // 3. checks_json includes checks_summary, top-level checks, and prefixed child flagged checks.
        let json = checks_json(&contract);
        assert_eq!(
            json["checks_summary"],
            serde_json::json!({"passed": 2, "warned": 2, "failed": 1})
        );
        let json_checks = json["checks"].as_array().expect("checks array");
        let names: Vec<&str> = json_checks
            .iter()
            .map(|c| c["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            vec![
                "parent_pass",
                "parent_warn",
                "sub_step/warn_dates",
                "sub_step/fail_keys"
            ]
        );
        assert_eq!(json_checks[2]["rows_returned"], 3);
        assert_eq!(json_checks[2]["severity"], "warn");
        assert_eq!(json_checks[2]["risk"], "stale child dates");
        assert_eq!(json_checks[3]["rows_returned"], 7);
        assert_eq!(json_checks[3]["severity"], "error");
        assert_eq!(json_checks[3]["risk"], "duplicate child keys");

        // 4. webhook payload carries folded checks and failed_checks (never passed checks).
        let body = serde_json::to_value(payload(&contract, Some("https://lake/r.json"))).unwrap();
        assert_eq!(
            body["checks"],
            serde_json::json!({"passed": 2, "warned": 2, "failed": 1})
        );
        assert_eq!(
            body["failed_checks"],
            serde_json::json!([
                {
                    "name": "parent_warn",
                    "severity": "warn",
                    "risk": "parent warn risk",
                    "rows_returned": 5,
                },
                {
                    "name": "sub_step/warn_dates",
                    "severity": "warn",
                    "risk": "stale child dates",
                    "rows_returned": 3,
                },
                {
                    "name": "sub_step/fail_keys",
                    "severity": "error",
                    "risk": "duplicate child keys",
                    "rows_returned": 7,
                },
            ])
        );

        // 5. Passing checks alone (even with folded child passed counts) emit nothing in
        //    write_flagged and keep webhook failed_checks empty.
        let mut passing_only = contract;
        passing_only
            .steps
            .retain(|s| s.name == "parent_pass" || s.name == "sub_step");
        if let Some(cr) = &mut passing_only.steps[1].child_run {
            cr.checks = ChecksSummary {
                passed: 2,
                warned: 0,
                failed: 0,
                not_run: 0,
            };
            cr.flagged_checks.clear();
        }
        passing_only.run.outcome = "success".to_string();
        passing_only.run.checks = ChecksSummary {
            passed: 3,
            warned: 0,
            failed: 0,
            not_run: 0,
        };
        let mut empty_buf = Vec::new();
        write_flagged(&mut empty_buf, &passing_only).unwrap();
        assert!(
            empty_buf.is_empty(),
            "{}",
            String::from_utf8_lossy(&empty_buf)
        );
        assert!(payload(&passing_only, None).failed_checks.is_empty());
    }

    #[cfg(feature = "http-fetch")]
    mod delivery {
        use super::super::*;
        use std::io::Read;
        use std::net::TcpListener;
        use std::time::Duration;

        fn quick() -> Policy {
            Policy {
                timeout: Duration::from_millis(300),
                attempts: 3,
                backoff: vec![Duration::from_millis(10)],
                public_only: false,
            }
        }

        /// A receiver answering each request with the next of `codes`, counting them.
        /// It reads each whole request before answering, so the client never meets a
        /// reset mid-send, and stops waiting after a few seconds so a test that sends
        /// fewer requests than expected fails on its count instead of hanging.
        fn receiver(codes: Vec<u16>) -> (String, std::thread::JoinHandle<usize>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/hook/secret-path", listener.local_addr().unwrap());
            let handle = std::thread::spawn(move || {
                let mut served = 0;
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                for code in codes {
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(_) if std::time::Instant::now() < deadline => {
                                std::thread::sleep(Duration::from_millis(5))
                            }
                            Err(_) => return served,
                        }
                    };
                    stream.set_nonblocking(false).unwrap();
                    read_request(&mut stream);
                    let extra = if code == 302 {
                        "location: http://127.0.0.1:1/elsewhere\r\n"
                    } else {
                        ""
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {code} X\r\n{extra}content-length: 0\r\nconnection: close\r\n\r\n"
                    );
                    served += 1;
                }
                served
            });
            (url, handle)
        }

        /// Read one request's headers and its `content-length` bytes of body.
        fn read_request(stream: &mut std::net::TcpStream) {
            let mut seen = Vec::new();
            let mut byte = [0u8; 1];
            while !seen.ends_with(b"\r\n\r\n") {
                match stream.read(&mut byte) {
                    Ok(1) => seen.push(byte[0]),
                    _ => return,
                }
            }
            let headers = String::from_utf8_lossy(&seen).to_lowercase();
            let length = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; length];
            let _ = stream.read_exact(&mut body);
        }

        #[test]
        fn a_500_is_retried_and_then_recorded_undelivered() {
            let (url, handle) = receiver(vec![500, 500, 500]);
            let d = deliver(&url, None, "id", b"{}", &quick());
            assert_eq!(handle.join().unwrap(), 3);
            assert!(!d.delivered);
            assert_eq!((d.attempts, d.status), (3, Some(500)));
            assert!(!d.error.unwrap().contains("secret-path"));
        }

        #[test]
        fn a_429_then_200_is_delivered() {
            let (url, handle) = receiver(vec![429, 200]);
            let d = deliver(&url, None, "id", b"{}", &quick());
            assert_eq!(handle.join().unwrap(), 2);
            assert!(d.delivered, "{d:?}");
            assert_eq!((d.attempts, d.status, d.error), (2, Some(200), None));
        }

        #[test]
        fn a_400_or_a_redirect_is_not_retried_or_followed() {
            for code in [400, 302] {
                let (url, handle) = receiver(vec![code]);
                let d = deliver(&url, None, "id", b"{}", &quick());
                assert_eq!(handle.join().unwrap(), 1);
                assert!(!d.delivered);
                assert_eq!((d.attempts, d.status), (1, Some(code)));
            }
        }

        #[test]
        fn a_receiver_that_never_answers_times_out_without_naming_the_url() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/hook/secret-path", listener.local_addr().unwrap());
            let started = std::time::Instant::now();
            let d = deliver(&url, None, "id", b"{}", &quick());
            drop(listener);
            assert!(started.elapsed() < Duration::from_secs(5));
            assert!(!d.delivered);
            assert_eq!(d.status, None);
            let error = d.error.unwrap();
            assert!(!error.contains("127.0.0.1"), "{error}");
            assert!(error.contains("did not answer"), "{error}");
        }

        #[test]
        fn the_default_policy_posts_to_a_private_receiver() {
            // Only the hosted runner asks for public addresses; on a laptop a
            // receiver on loopback or the local network is reached.
            let (url, handle) = receiver(vec![200]);
            let d = deliver(&url, None, "id", b"{}", &Policy::default());
            assert_eq!(handle.join().unwrap(), 1);
            assert!(d.delivered, "{d:?}");
        }

        #[test]
        fn public_only_refuses_a_private_receiver_without_sending_or_naming_it() {
            let (url, handle) = receiver(vec![200]);
            let d = deliver(
                &url,
                None,
                "id",
                b"{}",
                &Policy {
                    public_only: true,
                    ..quick()
                },
            );
            assert_eq!(handle.join().unwrap(), 0, "nothing reached the receiver");
            assert!(!d.delivered);
            assert_eq!((d.attempts, d.status), (0, None));
            let error = d.error.unwrap();
            assert_eq!(error, REFUSED_ADDRESS);
            assert!(!error.contains("127.0.0.1"), "{error}");
        }

        #[test]
        fn public_only_refuses_a_name_resolving_to_loopback() {
            // `localhost` resolves through the system, as a webhook host would.
            let d = deliver(
                "http://localhost:9/hook",
                None,
                "id",
                b"{}",
                &Policy {
                    public_only: true,
                    ..quick()
                },
            );
            assert_eq!(d.error.as_deref(), Some(REFUSED_ADDRESS));
        }

        #[test]
        fn a_refused_connection_does_not_name_the_url() {
            let port = TcpListener::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port();
            let url = format!("http://127.0.0.1:{port}/hook/secret-path");
            let d = deliver(&url, None, "id", b"{}", &quick());
            assert!(!d.delivered);
            let error = d.error.unwrap();
            assert!(
                !error.contains("127.0.0.1") && !error.contains("secret-path"),
                "{error}"
            );
        }
    }
}

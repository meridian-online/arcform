//! `reconcile@1`: match a column's values to entities held by a reference service, over
//! the reconciliation API that OpenRefine, Wikidata and others share.
//!
//! Each distinct value is sent once, `batch_size` to a request, as the `queries` form
//! field of a POST. The best candidate's id, name and score go beside every row holding
//! the value, with a status against the step's `threshold`; `candidates` names a second
//! table for the best `limit` of them.
//!
//! The threshold has no default because the API leaves a score's scale to the service.

// Only `run` needs the network; the rest checks and describes the step in every build.
#![cfg_attr(not(feature = "http-fetch"), allow(dead_code))]

use std::collections::BTreeMap;

use serde::Deserialize;
use serde_yaml::Value;

use super::headers_env::{HeaderSecret, headers_env_requirements, validate_headers_and_env};
use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    NewColumn, validate_column_name, validate_distinct_tables, validate_table_ref,
};
#[cfg(feature = "http-fetch")]
use crate::operator::column_transform::{append, derive_columns, distinct_values, text};
#[cfg(feature = "http-fetch")]
use crate::operator::http_fetch::connect_limit;
use crate::operator::{OpAssets, OpContext, Operator};

const NAME: &str = "reconcile";

/// Requests one batch is given before the step fails, the first included.
#[cfg(feature = "http-fetch")]
const MAX_ATTEMPTS: u32 = 4;

/// The longest wait before a request is sent again, whatever the service asks for.
#[cfg(feature = "http-fetch")]
const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// The longest one request may take.
#[cfg(feature = "http-fetch")]
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

fn default_prefix() -> String {
    "match_".to_string()
}

fn default_limit() -> u32 {
    5
}

fn default_batch_size() -> u32 {
    10
}

/// Typed `with:` configuration for `reconcile@1`.
#[derive(Deserialize)]
#[cfg_attr(test, derive(Debug))]
#[serde(deny_unknown_fields)]
pub(crate) struct ReconcileConfig {
    /// Source table or view in the pipeline database.
    input: String,
    /// Destination table created or replaced in the pipeline database.
    output: String,
    /// Column of `input` whose values are matched.
    column: String,
    /// The reconciliation service's address (http/https).
    service: String,
    /// The lowest score, on the service's own scale, at which a best candidate is a match.
    threshold: f64,
    /// Table the best `limit` candidates are written to. Omitted, only the best is kept.
    candidates: Option<String>,
    /// Id of the entity type candidates are limited to, as the service names it.
    #[serde(rename = "type")]
    entity_type: Option<String>,
    /// Most candidates kept for each value. Default: 5.
    #[serde(default = "default_limit")]
    limit: u32,
    /// Values sent in one request. Default: 10.
    #[serde(default = "default_batch_size")]
    batch_size: u32,
    /// Text before each new column's name. Default: `match_`.
    #[serde(default = "default_prefix")]
    prefix: String,
    /// Extra non-secret request headers.
    #[serde(default)]
    headers: BTreeMap<String, String>,
    /// Secret-backed request headers.
    #[serde(default)]
    headers_env: BTreeMap<String, HeaderSecret>,
}

impl ReconcileConfig {
    fn parse(with: &Value) -> Result<Self> {
        let refused = |msg: String| Error::ManifestValidation(format!("{NAME}: {msg}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refused(format!("invalid `with:` config: {e}")))?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        if let Some(candidates) = &cfg.candidates {
            validate_table_ref(NAME, "candidates", candidates)?;
            for (field, other) in [("input", &cfg.input), ("output", &cfg.output)] {
                if validate_distinct_tables(NAME, other, candidates).is_err() {
                    return Err(refused(format!(
                        "`candidates` ('{candidates}') must name a different table from \
                         `{field}` ('{other}')"
                    )));
                }
            }
        }
        if !cfg.prefix.is_empty() {
            validate_column_name(NAME, "prefix", &cfg.prefix)?;
        }
        let http = url::Url::parse(&cfg.service)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host());
        if !http {
            return Err(refused(format!(
                "`service: {}` is not an http or https address",
                cfg.service
            )));
        }
        if !cfg.threshold.is_finite() {
            return Err(refused("`threshold` must be a number".to_string()));
        }
        if cfg.limit == 0 || cfg.batch_size == 0 {
            return Err(refused(
                "`limit` and `batch_size` must each be 1 or more".to_string(),
            ));
        }
        validate_headers_and_env(NAME, &cfg.headers, &cfg.headers_env)?;
        Ok(cfg)
    }

    /// The `queries` form field for one batch: `q0`, `q1` and so on, each a value with the
    /// limit and the type the step gives. One candidate alone cannot show a tie, so at
    /// least two are asked for.
    fn queries(&self, batch: &[String]) -> serde_json::Value {
        batch
            .iter()
            .enumerate()
            .map(|(i, value)| {
                let mut query = serde_json::json!({ "query": value, "limit": self.limit.max(2) });
                if let Some(entity_type) = &self.entity_type {
                    query["type"] = entity_type.as_str().into();
                }
                (format!("q{i}"), query)
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    fn added(&self) -> Vec<NewColumn> {
        [
            ("status", "VARCHAR"),
            ("id", "VARCHAR"),
            ("name", "VARCHAR"),
            ("score", "DOUBLE"),
        ]
        .map(|(part, sql_type)| NewColumn {
            name: format!("{}{part}", self.prefix),
            sql_type,
        })
        .into()
    }
}

/// One entity a service offers for a value.
#[derive(Debug, Clone, PartialEq)]
struct Candidate {
    id: String,
    name: String,
    description: Option<String>,
    types: Option<String>,
    score: Option<f64>,
    /// The service's own claim that this is the match.
    confident: bool,
}

/// A JSON string, or a number written as one: services give ids and scores either way.
fn as_text(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// The candidates `response` gives for each of `count` queries, best first, or what is
/// wrong with it. A query the response leaves out is an error, never "no candidates":
/// read as none, a service's partial failure would become a finding about the data.
fn read_response(
    response: &serde_json::Value,
    count: usize,
) -> std::result::Result<Vec<Vec<Candidate>>, String> {
    (0..count)
        .map(|i| {
            let results = response[format!("q{i}")]["result"]
                .as_array()
                .ok_or_else(|| {
                    let said = ["message", "details", "error"]
                        .iter()
                        .find_map(|key| as_text(&response[*key]))
                        .map(|said| format!(": the service says {said:?}"))
                        .unwrap_or_default();
                    format!("the response holds no result for query q{i} of {count}{said}")
                })?;
            let mut candidates = results
                .iter()
                .map(|result| {
                    let id = as_text(&result["id"])
                        .ok_or_else(|| format!("a candidate for query q{i} has no id"))?;
                    // A type is an object with a name and an id, or its id alone.
                    let types: Vec<String> = result["type"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|t| {
                            as_text(&t["name"])
                                .or_else(|| as_text(&t["id"]))
                                .or_else(|| as_text(t))
                        })
                        .collect();
                    Ok(Candidate {
                        name: as_text(&result["name"]).unwrap_or_else(|| id.clone()),
                        id,
                        description: as_text(&result["description"]),
                        types: (!types.is_empty()).then(|| types.join(", ")),
                        score: result["score"].as_f64().or_else(|| {
                            result["score"]
                                .as_str()
                                .and_then(|s| s.trim().parse().ok())
                                .filter(|score: &f64| score.is_finite())
                        }),
                        confident: result["match"] == true,
                    })
                })
                .collect::<std::result::Result<Vec<_>, String>>()?;
            // A stable sort, so candidates that tie stay in the service's own order.
            candidates.sort_by(|a, b| {
                let score = |c: &Candidate| c.score.unwrap_or(f64::NEG_INFINITY);
                score(b)
                    .total_cmp(&score(a))
                    .then(b.confident.cmp(&a.confident))
            });
            Ok(candidates)
        })
        .collect()
}

/// `none` with no candidate, `matched` when the best scores `threshold` or more and
/// nothing else ties with it, and `review` otherwise. A tie goes to the one candidate the
/// service itself calls the match; between equals, the first is not evidence of anything.
fn status(candidates: &[Candidate], threshold: f64) -> &'static str {
    let Some(best) = candidates.first() else {
        return "none";
    };
    let tied = candidates
        .get(1)
        .is_some_and(|next| next.score == best.score && next.confident == best.confident);
    if best.score.is_some_and(|score| score >= threshold) && !tied {
        "matched"
    } else {
        "review"
    }
}

/// A failure sending the same request again would repeat, so the run does not retry it.
#[cfg(feature = "http-fetch")]
fn refused(message: String) -> Error {
    Error::StepExecution {
        step: NAME.to_string(),
        source: std::io::Error::other(message),
    }
}

/// Send one batch, waiting and sending it again on a 429, a 5xx or a dropped connection.
///
/// A redirect is refused with the address it names, not followed: the request carries the
/// column's values and perhaps a credential, and the step names where those go.
///
/// `agent` keeps the connection from one batch to the next. Near the deadline the request
/// has an agent of its own, since ureq takes the limit on connecting from the agent and
/// not from the request.
#[cfg(feature = "http-fetch")]
fn send(
    agent: &ureq::Agent,
    service: &str,
    headers: &[(String, String)],
    queries: &serde_json::Value,
    deadline: Option<std::time::Instant>,
) -> Result<serde_json::Value> {
    use std::time::{Duration, Instant};
    let out_of_time = || Error::StepTimeout {
        step: NAME.to_string(),
    };
    let queries = queries.to_string();
    let mut attempt = 1;
    loop {
        let left = match deadline {
            None => REQUEST_TIMEOUT,
            Some(at) => at
                .checked_duration_since(Instant::now())
                .filter(|left| !left.is_zero())
                .ok_or_else(out_of_time)?
                .min(REQUEST_TIMEOUT),
        };
        let connect = connect_limit(Some(left));
        let mut request = if connect < connect_limit(None) {
            ureq::builder()
                .redirects(0)
                .timeout_connect(connect)
                .build()
                .post(service)
        } else {
            agent.post(service)
        }
        .timeout(left);
        for (name, value) in headers {
            request = request.set(name, value);
        }
        let mut asked = None;
        let fault = match request.send_form(&[("queries", &queries)]) {
            Ok(response) if (200..300).contains(&response.status()) => {
                match response.into_string() {
                    Ok(body) => {
                        return serde_json::from_str(&body).map_err(|e| {
                            refused(format!("{NAME}: {service} did not answer with JSON: {e}"))
                        });
                    }
                    Err(e) => format!("reading the response: {e}"),
                }
            }
            Ok(response) => {
                let to = response
                    .header("Location")
                    .map(|to| {
                        format!(" to {to}; if that is the service's address, name it in `service`")
                    })
                    .unwrap_or_default();
                return Err(refused(format!(
                    "{NAME}: {service} answered {} and redirects{to}",
                    response.status()
                )));
            }
            Err(ureq::Error::Status(code, response)) => {
                let fault = format!("HTTP {code} {}", response.status_text());
                if code != 429 && code < 500 {
                    return Err(refused(format!("{NAME}: {service}: {fault}")));
                }
                asked = response
                    .header("Retry-After")
                    .and_then(|after| after.trim().parse().ok())
                    .map(Duration::from_secs);
                fault
            }
            Err(ureq::Error::Transport(e)) => e.to_string(),
        };
        if deadline.is_some_and(|at| at.saturating_duration_since(Instant::now()).is_zero()) {
            return Err(out_of_time());
        }
        if attempt == MAX_ATTEMPTS {
            return Err(super::fetch_failed(format!(
                "{NAME}: {service}: {fault}, after {attempt} attempts"
            )));
        }
        let wait = asked
            .unwrap_or(Duration::from_secs(1 << (attempt - 1)))
            .min(MAX_WAIT);
        if deadline.is_some_and(|at| Instant::now() + wait >= at) {
            return Err(out_of_time());
        }
        std::thread::sleep(wait);
        attempt += 1;
    }
}

/// Write the best `limit` candidates to `table`, one row each, ranked from 1 within its
/// value.
#[cfg(feature = "http-fetch")]
fn write_candidates(
    conn: &duckdb::Connection,
    table: &str,
    found: &BTreeMap<&str, Vec<Candidate>>,
    limit: u32,
) -> std::result::Result<(), String> {
    use crate::operator::column_transform::{quote_table_ref, split_table_ref};
    use duckdb::types::Value as Cell;
    let staged = "__arc_reconcile_candidates";
    let fault = |e: duckdb::Error| format!("write candidates table '{table}': {e}");
    conn.execute_batch(&format!(
        "CREATE TEMP TABLE {staged} (value VARCHAR, rank INTEGER, id VARCHAR, name VARCHAR, \
         description VARCHAR, types VARCHAR, score DOUBLE, service_match BOOLEAN);"
    ))
    .map_err(fault)?;
    let rows = found
        .iter()
        .flat_map(|(value, candidates)| {
            candidates
                .iter()
                .take(limit as usize)
                .zip(1..)
                .map(|(c, rank)| {
                    vec![
                        text(Some(*value)),
                        Cell::Int(rank),
                        text(Some(c.id.as_str())),
                        text(Some(c.name.as_str())),
                        text(c.description.as_deref()),
                        text(c.types.as_deref()),
                        c.score.map_or(Cell::Null, Cell::Double),
                        Cell::Boolean(c.confident),
                    ]
                })
        })
        .collect();
    append(conn, staged, rows)?;
    if let (Some(schema), _) = split_table_ref(table) {
        conn.execute_batch(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};",
            crate::contract::quote_ident(schema)
        ))
        .map_err(fault)?;
    }
    conn.execute_batch(&format!(
        "CREATE OR REPLACE TABLE {} AS SELECT * FROM temp.{staged} ORDER BY value, rank;\n\
         DROP TABLE temp.{staged};",
        quote_table_ref(table)
    ))
    .map_err(fault)
}

/// Operator `reconcile@1`.
pub(crate) struct Reconcile;

impl Operator for Reconcile {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    /// The matches come from the network, so `arc test` must be given them.
    fn ingress(&self) -> bool {
        true
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = ReconcileConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        if let Some(candidates) = cfg.candidates {
            assets.record_produces(candidates, AssetKind::Table);
        }
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<crate::secrets::SecretRequirement>> {
        Ok(headers_env_requirements(
            &ReconcileConfig::parse(with)?.headers_env,
        ))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(super::transport_missing(NAME, NAME, "http-fetch"))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use duckdb::types::Value as Cell;
        let cfg = ReconcileConfig::parse(with)?;
        let secrets = super::headers_env::resolve_headers_env(&cfg.headers_env, ctx)?;
        let headers = super::http_fetch::request_headers(&cfg.headers, &secrets, true);
        let deadline = ctx.timeout.map(|limit| std::time::Instant::now() + limit);

        // Every answer is in hand before anything is written, so a service that fails part
        // way leaves the last run's tables as they were.
        let added = cfg.added();
        let values = distinct_values(NAME, ctx.db_path, &cfg.input, &cfg.column, &added)?;
        let agent = ureq::builder()
            .redirects(0)
            .timeout_connect(connect_limit(None))
            .build();
        let mut found: BTreeMap<&str, Vec<Candidate>> = BTreeMap::new();
        for batch in values.chunks(cfg.batch_size as usize) {
            let queries = cfg.queries(batch);
            let response = send(&agent, &cfg.service, &headers, &queries, deadline)?;
            let read = read_response(&response, batch.len())
                .map_err(|e| refused(format!("{NAME}: {}: {e}", cfg.service)))?;
            found.extend(batch.iter().map(String::as_str).zip(read));
        }

        let decided: BTreeMap<&str, Vec<Cell>> = found
            .iter()
            .map(|(value, candidates)| {
                let best = candidates.first();
                let row = vec![
                    text(Some(status(candidates, cfg.threshold))),
                    text(best.map(|c| c.id.as_str())),
                    text(best.map(|c| c.name.as_str())),
                    best.and_then(|c| c.score).map_or(Cell::Null, Cell::Double),
                ];
                (*value, row)
            })
            .collect();
        derive_columns(
            NAME,
            ctx.db_path,
            &cfg.input,
            &cfg.output,
            &[&cfg.column],
            &added,
            |given| match given[0].as_deref().map(str::trim) {
                // Never asked, so there is no status to give.
                None | Some("") => Ok(vec![Cell::Null; added.len()]),
                Some(value) => decided.get(value).cloned().ok_or_else(|| {
                    format!("'{value}' was not in '{}' when it was read", cfg.input)
                }),
            },
            |conn| match &cfg.candidates {
                Some(table) => write_candidates(conn, table, &found, cfg.limit),
                None => Ok(()),
            },
        )?;
        Ok(StepOutput {
            stdout: None,
            stderr: String::new(),
            report: None,
            child_run: None,
        })
    }
}

/// What a step from `with` acts on, for the catalogue's plan test.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = ReconcileConfig::parse(with)?;
    let secrets: Vec<(String, String)> = cfg
        .headers_env
        .iter()
        .map(|(k, s)| (k.clone(), s.format_value(s.env_var())))
        .collect();
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "service": cfg.service,
        "threshold": cfg.threshold,
        "candidates": cfg.candidates,
        "queries": cfg.queries(&["value".to_string()]),
        "batch_size": cfg.batch_size,
        "added": cfg.added().iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
        "headers": super::http_fetch::request_headers(&cfg.headers, &[], true),
        "headers_env": secrets,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn candidate(score: Option<f64>, confident: bool) -> Candidate {
        Candidate {
            id: "Q1".into(),
            name: "One".into(),
            description: None,
            types: None,
            score,
            confident,
        }
    }

    #[test]
    fn a_header_taken_from_the_environment_is_a_secret_the_step_requires() {
        let with = serde_yaml::from_str(
            "{ input: a, output: b, column: c, service: 'https://x.example/', threshold: 1, \
             headers_env: { X-Api-Key: BANK_KEY } }",
        )
        .unwrap();
        let required = Reconcile.required_secrets(&with).unwrap();
        let names: Vec<&str> = required.iter().map(|s| s.env_var.as_str()).collect();
        assert_eq!(names, ["BANK_KEY"]);
    }

    /// 192.0.2.1 is set aside for documentation, so nothing answers there.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn a_service_that_never_answers_ends_at_the_time_limit() {
        use std::time::{Duration, Instant};
        let agent = ureq::builder().redirects(0).build();
        let started = Instant::now();
        let limit = Some(started + Duration::from_secs(1));
        let sent = send(&agent, "http://192.0.2.1/", &[], &json!({}), limit);
        assert!(matches!(sent, Err(Error::StepTimeout { .. })), "{sent:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// Opening a connection for each batch would slow a long column down, so only a request
    /// near its deadline has one of its own.
    #[cfg(feature = "http-fetch")]
    #[test]
    fn batches_sent_with_time_to_spare_share_a_connection() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{Duration, Instant};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let service = format!("http://{}/", listener.local_addr().unwrap());
        let opened = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&opened);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                count.fetch_add(1, Ordering::SeqCst);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream);
                    loop {
                        let mut length = 0;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let line = line.trim().to_ascii_lowercase();
                            if line.is_empty() {
                                break;
                            }
                            if let Some(n) = line.strip_prefix("content-length:") {
                                length = n.trim().parse().unwrap();
                            }
                        }
                        let mut body = vec![0; length];
                        reader.read_exact(&mut body).unwrap();
                        let answer = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}";
                        reader.get_mut().write_all(answer).unwrap();
                    }
                });
            }
        });

        let agent = ureq::builder().redirects(0).build();
        let ask = |limit| send(&agent, &service, &[], &json!({}), limit).unwrap();
        ask(None);
        ask(Some(Instant::now() + Duration::from_secs(3600)));
        assert_eq!(opened.load(Ordering::SeqCst), 1);
        ask(Some(Instant::now() + Duration::from_secs(20)));
        assert_eq!(opened.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_status_needs_the_score_and_an_outright_best() {
        let at = |scores: &[(Option<f64>, bool)]| {
            let list: Vec<_> = scores.iter().map(|(s, c)| candidate(*s, *c)).collect();
            status(&list, 90.0)
        };
        assert_eq!(at(&[]), "none");
        assert_eq!(at(&[(Some(90.0), false)]), "matched");
        assert_eq!(at(&[(Some(89.9), false)]), "review");
        assert_eq!(at(&[(Some(100.0), false), (Some(80.0), false)]), "matched");
        assert_eq!(at(&[(Some(100.0), false), (Some(100.0), false)]), "review");
        assert_eq!(at(&[(Some(100.0), true), (Some(100.0), false)]), "matched");
        assert_eq!(at(&[(None, true)]), "review");
    }

    #[test]
    fn candidates_are_read_best_first_in_each_form_services_write() {
        let read = read_response(
            &json!({
                "q0": { "result": [
                    { "id": "a", "name": "A", "score": 40, "match": false, "type": ["/org"] },
                    { "id": 7, "score": "95.5", "match": true, "description": "seven",
                      "type": [{ "id": "t1", "name": "Bank" }, { "id": "t2" }] },
                    { "id": "c", "name": "C" },
                ] },
                "q1": { "result": [] },
            }),
            2,
        )
        .unwrap();
        let ids: Vec<&str> = read[0].iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["7", "a", "c"]);
        assert_eq!(
            read[0][0],
            Candidate {
                id: "7".into(),
                name: "7".into(),
                description: Some("seven".into()),
                types: Some("Bank, t2".into()),
                score: Some(95.5),
                confident: true,
            }
        );
        assert_eq!(read[0][1].types.as_deref(), Some("/org"));
        assert_eq!(read[0][2].score, None);
        assert!(read[1].is_empty());
    }

    #[test]
    fn a_query_the_service_did_not_answer_is_an_error_not_an_empty_result() {
        let partial = json!({ "q0": { "result": [] } });
        assert!(read_response(&partial, 2).unwrap_err().contains("query q1"));
        let failed = json!({ "status": "error", "message": "too many queries" });
        assert!(
            read_response(&failed, 1)
                .unwrap_err()
                .contains("too many queries")
        );
        let nameless = json!({ "q0": { "result": [{ "name": "x" }] } });
        assert!(read_response(&nameless, 1).unwrap_err().contains("no id"));
    }

    #[test]
    fn a_step_names_a_service_and_tables_it_can_use() {
        let base = "input: a, output: b, column: c, threshold: 90";
        let refused = |rest: &str| {
            ReconcileConfig::parse(&serde_yaml::from_str(&format!("{{{base}, {rest}}}")).unwrap())
                .err()
                .unwrap_or_else(|| panic!("{rest} was admitted"))
                .to_string()
        };
        assert!(refused("service: 'file:///x'").contains("not an http or https address"));
        let ok = "service: 'https://example.org/api'";
        assert!(refused(&format!("{ok}, candidates: main.B")).contains("`output` ('b')"));
        assert!(refused(&format!("{ok}, candidates: a")).contains("`input` ('a')"));
        assert!(refused(&format!("{ok}, limit: 0")).contains("1 or more"));
        assert!(refused(&format!("{ok}, headers: {{Authorization: x}}")).contains("headers_env"));
    }
}

//! `google_sheets_write@1` replaces what one sheet of a Google Sheets spreadsheet holds
//! with a table, over the Sheets API v4.
//!
//! A step's credential is a secret it names in `credentials_env`: a service account's
//! JSON key, exchanged for an access token on each run, or an access token itself. It
//! is sent to Google's two addresses below and nowhere else, and no redirect is
//! followed. Text goes as text, never as something for Sheets to interpret, so a value
//! starting with `=` does not become a formula.

use serde::Deserialize;
use serde_yaml::Value;

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::validate_table_ref;
use crate::operator::table_cells::preview_table;
use crate::operator::{OpAssets, OpContext, Operator};
use crate::secrets::{SecretRequirement, is_env_var_name};

const NAME: &str = "google_sheets_write";
const SPREADSHEET_URL: &str = "https://docs.google.com/spreadsheets/d/";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GoogleSheetsWriteConfig {
    /// Table or view in the pipeline database.
    input: String,
    /// The spreadsheet's id, or its address in the browser.
    spreadsheet: String,
    /// The sheet (tab) whose contents are replaced, made when the spreadsheet has none
    /// of that name.
    sheet: String,
    /// Environment variable holding the credential.
    credentials_env: String,
}

impl GoogleSheetsWriteConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let refuse = |message: &str| Error::ManifestValidation(format!("{NAME}: {message}"));
        let cfg: Self = serde_yaml::from_value(with.clone())
            .map_err(|e| refuse(&format!("invalid `with:` config: {e}")))?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        if cfg.id().is_none() {
            return Err(refuse(&format!(
                "`spreadsheet` must be a spreadsheet's id, or its address starting \
                 `{SPREADSHEET_URL}`"
            )));
        }
        if cfg.sheet.trim().is_empty() {
            return Err(refuse("`sheet` must name a sheet of the spreadsheet"));
        }
        if !is_env_var_name(&cfg.credentials_env) {
            return Err(refuse(
                "`credentials_env` must be the name of an environment variable, such as \
                 GOOGLE_SHEETS_KEY, and not the credential itself",
            ));
        }
        Ok(cfg)
    }

    fn id(&self) -> Option<&str> {
        let id = match self.spreadsheet.strip_prefix(SPREADSHEET_URL) {
            Some(rest) => rest.split(['/', '?', '#']).next().unwrap_or_default(),
            None => self.spreadsheet.as_str(),
        };
        let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
        (!id.is_empty() && id.chars().all(allowed)).then_some(id)
    }
}

pub(crate) struct GoogleSheetsWrite;

impl Operator for GoogleSheetsWrite {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn publishes(&self) -> bool {
        true
    }

    fn outputs_have_validators(&self) -> bool {
        false
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = GoogleSheetsWriteConfig::parse(with)?;
        let id = cfg.id().expect("parse checked the spreadsheet");
        let mut assets = OpAssets::default();
        assets.record_produces(
            format!("{SPREADSHEET_URL}{id}/edit#{}", cfg.sheet),
            AssetKind::Remote,
        );
        assets.record_reads(cfg.input, AssetKind::Table);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<SecretRequirement>> {
        let cfg = GoogleSheetsWriteConfig::parse(with)?;
        Ok(vec![SecretRequirement {
            env_var: cfg.credentials_env,
            slot: "credentials".to_string(),
            group_kind: None,
            required: true,
            sensitive: true,
        }])
    }

    fn preview_sql(&self, with: &Value, _dir: &std::path::Path) -> Result<Option<String>> {
        Ok(Some(preview_table(
            &GoogleSheetsWriteConfig::parse(with)?.input,
        )))
    }

    #[cfg(not(feature = "http-fetch"))]
    fn missing_feature(&self) -> Option<&'static str> {
        Some("http-fetch")
    }

    #[cfg(not(feature = "http-fetch"))]
    fn run(&self, _with: &Value, _ctx: &OpContext) -> Result<StepOutput> {
        Err(crate::operator::transport_missing(NAME, NAME, "http-fetch"))
    }

    #[cfg(feature = "http-fetch")]
    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        use crate::operator::table_cells::failed;

        let cfg = GoogleSheetsWriteConfig::parse(with)?;
        let credential = ctx.secret(&cfg.credentials_env)?;
        let conn = crate::scratch_duckdb::open(ctx.db_path)
            .map_err(|e| failed(NAME, format!("open db {}: {e}", ctx.db_path.display())))?;
        let google = api::Google::new(api::SHEETS, api::TOKEN);
        let rows = google
            .signed_in(credential)
            .and_then(|google| google.replace(&conn, &cfg))?;
        Ok(StepOutput {
            stderr: format!("{NAME}: wrote {rows} row(s) to the sheet {}\n", cfg.sheet),
            stdout: None,
            report: None,
            child_run: None,
        })
    }
}

#[cfg(feature = "http-fetch")]
mod api {
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
    use serde_json::{Value as Json, json};

    use super::{GoogleSheetsWriteConfig, NAME};
    use crate::error::Result;
    use crate::operator::table_cells::{Cell, Column, Kind, columns, failed, for_each_row};

    pub(super) const SHEETS: &str = "https://sheets.googleapis.com/v4/spreadsheets";
    pub(super) const TOKEN: &str = "https://oauth2.googleapis.com/token";
    const SCOPE: &str = "https://www.googleapis.com/auth/spreadsheets";

    /// Cells sent in one request. Google applies a request whole or not at all, so a
    /// table within this is replaced in one go.
    const CELLS_PER_REQUEST: usize = 100_000;

    /// Days from 1899-12-30, the day a sheet counts dates from, to 1970-01-01.
    const SHEET_EPOCH: i64 = 25_569;
    const MILLIS_PER_DAY: f64 = 86_400_000.0;

    #[derive(serde::Deserialize)]
    struct ServiceAccount {
        client_email: String,
        private_key: String,
    }

    pub(super) struct Google {
        agent: ureq::Agent,
        sheets: String,
        token_url: String,
        token: String,
        pub(super) cells_per_request: usize,
    }

    impl Google {
        pub(super) fn new(sheets: &str, token_url: &str) -> Self {
            let agent = ureq::AgentBuilder::new()
                .user_agent(&crate::user_agent::naming_caller(concat!(
                    "arc/",
                    env!("CARGO_PKG_VERSION")
                )))
                // Each request carries a credential, which a redirect must not move.
                .redirects(0)
                .timeout_connect(Duration::from_secs(10))
                .timeout_read(Duration::from_secs(180))
                .timeout_write(Duration::from_secs(180))
                .build();
            Google {
                agent,
                sheets: sheets.to_string(),
                token_url: token_url.to_string(),
                token: String::new(),
                cells_per_request: CELLS_PER_REQUEST,
            }
        }

        /// Hold an access token: `credential` itself, or the one Google gives for the
        /// service account key it is.
        pub(super) fn signed_in(mut self, credential: &str) -> Result<Self> {
            let credential = credential.trim();
            if !credential.starts_with('{') {
                self.token = credential.to_string();
                return Ok(self);
            }
            // The parser's own message can quote the text it stopped at.
            let account: ServiceAccount = serde_json::from_str(credential).map_err(|_| {
                failed(
                    NAME,
                    "the credential is JSON but not a service account key, which holds \
                     `client_email` and `private_key`",
                )
            })?;
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let assertion = signed_claims(&account, &self.token_url, now)?;
            let answer = answer_of(
                "sign in to Google",
                self.agent.post(&self.token_url).send_form(&[
                    ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
                    ("assertion", &assertion),
                ]),
            )?;
            self.token = answer["access_token"]
                .as_str()
                .ok_or_else(|| failed(NAME, "sign in to Google: the answer held no access token"))?
                .to_string();
            Ok(self)
        }

        fn update(&self, id: &str, requests: Vec<Json>) -> Result<()> {
            answer_of(
                "write the sheet",
                self.agent
                    .post(&format!("{}/{id}:batchUpdate", self.sheets))
                    .set("Authorization", &format!("Bearer {}", self.token))
                    .set("Content-Type", "application/json")
                    .send_string(&json!({ "requests": requests }).to_string()),
            )
            .map(|_| ())
        }

        /// The requests that leave the sheet `title` there with room for `rows` by
        /// `width` cells, and its id. It is only ever made larger.
        fn make_room(
            &self,
            id: &str,
            title: &str,
            rows: u64,
            width: u64,
        ) -> Result<(Vec<Json>, i64)> {
            let held = answer_of(
                "open the spreadsheet",
                self.agent
                    .get(&format!("{}/{id}", self.sheets))
                    .query("fields", "sheets.properties")
                    .set("Authorization", &format!("Bearer {}", self.token))
                    .call(),
            )?;
            let sheets: Vec<&Json> = held["sheets"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|sheet| &sheet["properties"])
                .collect();
            let id_of = |sheet: &Json| sheet["sheetId"].as_i64().unwrap_or(0);
            let Some(sheet) = sheets.iter().find(|sheet| sheet["title"] == title) else {
                let new = free_sheet_id(|new| sheets.iter().any(|sheet| id_of(sheet) == new))?;
                let add = json!({ "addSheet": { "properties": {
                    "sheetId": new,
                    "title": title,
                    "gridProperties": { "rowCount": rows, "columnCount": width },
                } } });
                return Ok((vec![add], new));
            };
            let grid = &sheet["gridProperties"];
            let (Some(has_rows), Some(has_width)) =
                (grid["rowCount"].as_u64(), grid["columnCount"].as_u64())
            else {
                return Err(failed(
                    NAME,
                    format!("the sheet {title} is not a grid of cells, such as a chart on its own"),
                ));
            };
            let id = id_of(sheet);
            if has_rows >= rows && has_width >= width {
                return Ok((Vec::new(), id));
            }
            let grow = json!({ "updateSheetProperties": {
                "properties": { "sheetId": id, "gridProperties": {
                    "rowCount": rows.max(has_rows),
                    "columnCount": width.max(has_width),
                } },
                "fields": "gridProperties.rowCount,gridProperties.columnCount",
            } });
            Ok((vec![grow], id))
        }

        /// Replace what the sheet holds with the table's column names and rows, and say
        /// how many rows there were.
        pub(super) fn replace(
            &self,
            conn: &duckdb::Connection,
            cfg: &GoogleSheetsWriteConfig,
        ) -> Result<u64> {
            let id = cfg.id().expect("parse checked the spreadsheet");
            let columns = columns(NAME, conn, &cfg.input)?;
            let rows: u64 = conn
                .query_row(
                    &format!(
                        "SELECT count(*) FROM ({})",
                        super::preview_table(&cfg.input)
                    ),
                    [],
                    |row| row.get(0),
                )
                .map_err(|e| failed(NAME, format!("count `{}`: {e}", cfg.input)))?;
            // A row below the column names even for an empty table: the date formats
            // start there, and must start inside the sheet.
            let (mut requests, sheet) =
                self.make_room(id, &cfg.sheet, rows.max(1) + 1, columns.len() as u64)?;
            requests.extend(date_formats(sheet, &columns));

            let header = columns
                .iter()
                .map(|column| Cell::Text(column.name.clone()))
                .collect::<Vec<_>>();
            let mut pending = vec![row_json(&columns, header)];
            let mut sent = 0;
            let per_request = (self.cells_per_request / columns.len().max(1)).max(1);
            let mut send = |pending: &mut Vec<Json>| {
                // The first request names the whole sheet, which empties every cell its
                // rows do not reach. The rest each start below the last.
                let place = if sent == 0 {
                    ("range", json!({ "sheetId": sheet }))
                } else {
                    let start = json!({ "sheetId": sheet, "rowIndex": sent, "columnIndex": 0 });
                    ("start", start)
                };
                sent += pending.len();
                let mut update = json!({
                    "rows": std::mem::take(pending),
                    "fields": "userEnteredValue",
                });
                update[place.0] = place.1;
                requests.push(json!({ "updateCells": update }));
                self.update(id, std::mem::take(&mut requests))
            };
            for_each_row(NAME, conn, &cfg.input, &columns, |row| {
                if pending.len() == per_request {
                    send(&mut pending)?;
                }
                pending.push(row_json(&columns, row));
                Ok(())
            })?;
            send(&mut pending)?;
            Ok(rows)
        }
    }

    /// An id for a new sheet, picked at random from the 31 bits Google's ids have, as
    /// Google picks its own, so that runs adding sheets at once do not pick the same one.
    fn free_sheet_id(taken: impl Fn(i64) -> bool) -> Result<i64> {
        let random = ring::rand::SystemRandom::new();
        loop {
            let bytes: [u8; 4] = ring::rand::generate(&random)
                .map_err(|_| failed(NAME, "no random number for the new sheet's id"))?
                .expose();
            let new = i64::from(u32::from_le_bytes(bytes) >> 1);
            // An id of 0 asks Google to pick, so the requests after this one would
            // name no sheet.
            if new != 0 && !taken(new) {
                return Ok(new);
            }
        }
    }

    /// A date is a number in a sheet, so its column is told to show one. No other
    /// column's format is touched.
    fn date_formats(sheet: i64, columns: &[Column]) -> Vec<Json> {
        columns
            .iter()
            .enumerate()
            .filter_map(|(i, column)| {
                let (kind, pattern) = match column.kind {
                    Kind::Date => ("DATE", "yyyy-mm-dd"),
                    Kind::Timestamp => ("DATE_TIME", "yyyy-mm-dd hh:mm:ss"),
                    _ => return None,
                };
                Some(json!({ "repeatCell": {
                    "range": {
                        "sheetId": sheet, "startRowIndex": 1,
                        "startColumnIndex": i, "endColumnIndex": i + 1,
                    },
                    "cell": { "userEnteredFormat": {
                        "numberFormat": { "type": kind, "pattern": pattern },
                    } },
                    "fields": "userEnteredFormat.numberFormat",
                } }))
            })
            .collect()
    }

    fn row_json(columns: &[Column], row: Vec<Cell>) -> Json {
        let cells: Vec<Json> = columns
            .iter()
            .zip(row)
            .map(|(column, cell)| {
                let value = match (column.kind, cell) {
                    (_, Cell::Missing) => return json!({}),
                    (Kind::Date, Cell::Whole(days)) => {
                        json!({ "numberValue": days + SHEET_EPOCH })
                    }
                    (Kind::Timestamp, Cell::Whole(millis)) => {
                        json!({ "numberValue": SHEET_EPOCH as f64 + millis as f64 / MILLIS_PER_DAY })
                    }
                    (_, Cell::Whole(v)) => json!({ "numberValue": v }),
                    (_, Cell::Number(v)) => json!({ "numberValue": v }),
                    (_, Cell::Text(v)) => json!({ "stringValue": v }),
                    (_, Cell::Boolean(v)) => json!({ "boolValue": v }),
                };
                json!({ "userEnteredValue": value })
            })
            .collect();
        json!({ "values": cells })
    }

    /// Google's JSON answer, or the failure, with the reason Google gave.
    fn answer_of(
        doing: &str,
        sent: std::result::Result<ureq::Response, ureq::Error>,
    ) -> Result<Json> {
        let refused = |status: u16, response: ureq::Response| {
            let body: Json = serde_json::from_reader(response.into_reader()).unwrap_or_default();
            let reason = body["error"]["message"]
                .as_str()
                .or(body["error_description"].as_str())
                .or(body["error"].as_str())
                .unwrap_or("Google gave no reason");
            failed(NAME, format!("{doing}: {status}: {reason}"))
        };
        match sent {
            Ok(response) if (200..300).contains(&response.status()) => {
                serde_json::from_reader(response.into_reader())
                    .map_err(|e| failed(NAME, format!("{doing}: read the answer: {e}")))
            }
            Ok(response) => Err(refused(response.status(), response)),
            Err(ureq::Error::Status(status, response)) => Err(refused(status, response)),
            Err(ureq::Error::Transport(e)) => Err(failed(NAME, format!("{doing}: {e}"))),
        }
    }

    /// The service account's request for an access token, signed with its key.
    fn signed_claims(account: &ServiceAccount, token_url: &str, now: u64) -> Result<String> {
        let unusable = || {
            failed(
                NAME,
                "the service account's `private_key` is not an RSA key",
            )
        };
        let der: String = account
            .private_key
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .map(str::trim)
            .collect();
        let der = STANDARD.decode(der).map_err(|_| unusable())?;
        let key = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| unusable())?;
        let part = |json: Json| URL_SAFE_NO_PAD.encode(json.to_string());
        let claims = format!(
            "{}.{}",
            part(json!({ "alg": "RS256", "typ": "JWT" })),
            part(json!({
                "iss": account.client_email,
                "scope": SCOPE,
                "aud": token_url,
                "iat": now,
                "exp": now + 3600,
            }))
        );
        let mut signature = vec![0; key.public().modulus_len()];
        key.sign(
            &ring::signature::RSA_PKCS1_SHA256,
            &ring::rand::SystemRandom::new(),
            claims.as_bytes(),
            &mut signature,
        )
        .map_err(|_| unusable())?;
        Ok(format!("{claims}.{}", URL_SAFE_NO_PAD.encode(signature)))
    }

    #[cfg(test)]
    mod tests {
        use std::collections::BTreeMap;
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::sync::{Arc, Mutex};

        use super::*;

        struct Tab {
            title: String,
            rows: u64,
            width: u64,
            cells: BTreeMap<(u64, u64), Json>,
        }

        /// The part of Google's service these tests need: one spreadsheet, whose sheets
        /// it changes as the Sheets API documents each request to, and the sign-in.
        #[derive(Default)]
        struct Fake {
            tabs: BTreeMap<i64, Tab>,
            updates: usize,
            formats: Vec<Json>,
            assertion: String,
            /// Another run adds a sheet of its own after the next read of the sheets,
            /// taking the id after the highest there.
            another_run_adds: bool,
        }

        impl Fake {
            fn answer(&mut self, head: &str, body: &str) -> (u16, Json) {
                let refused = |why: &str| (400, json!({ "error": { "message": why } }));
                if head.starts_with("POST /token ") {
                    self.assertion = body.split("assertion=").nth(1).unwrap().to_string();
                    return (200, json!({ "access_token": "from-key" }));
                }
                if head.starts_with("GET /moved") {
                    return (302, json!({}));
                }
                let signed_in = head
                    .to_ascii_lowercase()
                    .lines()
                    .any(|line| line.starts_with("authorization: bearer from-key"));
                if !signed_in {
                    return (401, json!({ "error": { "message": "no such login" } }));
                }
                if head.starts_with("GET /book?fields=sheets.properties ") {
                    let sheets: Vec<Json> = self
                        .tabs
                        .iter()
                        .map(|(id, tab)| {
                            json!({ "properties": {
                                "sheetId": id, "title": tab.title,
                                "gridProperties": { "rowCount": tab.rows, "columnCount": tab.width },
                            } })
                        })
                        .collect();
                    if std::mem::take(&mut self.another_run_adds) {
                        let next = self.tabs.keys().max().unwrap_or(&0) + 1;
                        let theirs = Tab {
                            title: "Theirs".into(),
                            rows: 1,
                            width: 1,
                            cells: BTreeMap::new(),
                        };
                        self.tabs.insert(next, theirs);
                    }
                    return (200, json!({ "sheets": sheets }));
                }
                assert!(head.starts_with("POST /book:batchUpdate "), "{head}");
                self.updates += 1;
                let body: Json = serde_json::from_str(body).unwrap();
                for request in body["requests"].as_array().unwrap() {
                    let (name, request) = request.as_object().unwrap().iter().next().unwrap();
                    match name.as_str() {
                        "addSheet" => {
                            let new = &request["properties"];
                            if new["sheetId"] == 0 {
                                return refused("an id for Google to pick");
                            }
                            let id = new["sheetId"].as_i64().unwrap();
                            if self.tabs.contains_key(&id) {
                                return refused(&format!("Sheet with id {id} already exists"));
                            }
                            self.tabs.insert(
                                id,
                                Tab {
                                    title: new["title"].as_str().unwrap().to_string(),
                                    rows: new["gridProperties"]["rowCount"].as_u64().unwrap(),
                                    width: new["gridProperties"]["columnCount"].as_u64().unwrap(),
                                    cells: BTreeMap::new(),
                                },
                            );
                        }
                        "updateSheetProperties" => {
                            let new = &request["properties"];
                            let tab = self
                                .tabs
                                .get_mut(&new["sheetId"].as_i64().unwrap())
                                .unwrap();
                            tab.rows = new["gridProperties"]["rowCount"].as_u64().unwrap();
                            tab.width = new["gridProperties"]["columnCount"].as_u64().unwrap();
                        }
                        "repeatCell" => {
                            let range = &request["range"];
                            let tab = &self.tabs[&range["sheetId"].as_i64().unwrap()];
                            if range["startRowIndex"].as_u64().unwrap() >= tab.rows {
                                return refused("a format outside the grid");
                            }
                            self.formats.push(request.clone());
                        }
                        "updateCells" => {
                            assert_eq!(request["fields"], "userEnteredValue");
                            let whole = request.get("range").is_some();
                            let place = if whole { "range" } else { "start" };
                            let place = &request[place];
                            let tab = self
                                .tabs
                                .get_mut(&place["sheetId"].as_i64().unwrap())
                                .unwrap();
                            if whole {
                                tab.cells.clear();
                            }
                            let top = place["rowIndex"].as_u64().unwrap_or(0);
                            for (r, row) in request["rows"].as_array().unwrap().iter().enumerate() {
                                for (c, cell) in
                                    row["values"].as_array().unwrap().iter().enumerate()
                                {
                                    let at = (top + r as u64, c as u64);
                                    if at.0 >= tab.rows || at.1 >= tab.width {
                                        return refused("outside the grid");
                                    }
                                    match cell.get("userEnteredValue") {
                                        Some(value) => tab.cells.insert(at, value.clone()),
                                        None => tab.cells.remove(&at),
                                    };
                                }
                            }
                        }
                        other => return refused(other),
                    }
                }
                (200, json!({}))
            }
        }

        fn serve(fake: Fake) -> (String, Arc<Mutex<Fake>>) {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let shared = Arc::new(Mutex::new(fake));
            let held = Arc::clone(&shared);
            let own = address.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        if reader.read_line(&mut head).unwrap() == 0 {
                            break;
                        }
                    }
                    let length = head
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                        .unwrap_or(0usize);
                    let mut body = vec![0; length];
                    reader.read_exact(&mut body).unwrap();
                    let (status, answer) = held
                        .lock()
                        .unwrap()
                        .answer(&head, &String::from_utf8(body).unwrap());
                    let answer = answer.to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nLocation: {own}/token\r\nConnection: close\r\n\r\n{answer}",
                        answer.len()
                    );
                }
            });
            (address, shared)
        }

        fn config(sheet: &str) -> GoogleSheetsWriteConfig {
            let with = json!({
                "input": "t", "spreadsheet": "book", "sheet": sheet, "credentials_env": "KEY",
            });
            GoogleSheetsWriteConfig::parse(&serde_yaml::to_value(with).unwrap()).unwrap()
        }

        fn table(select: &str) -> duckdb::Connection {
            let conn = crate::scratch_duckdb::open_in_memory().unwrap();
            conn.execute_batch(&format!("CREATE TABLE t AS {select}"))
                .unwrap();
            conn
        }

        fn google(address: &str) -> Google {
            Google::new(address, &format!("{address}/token"))
                .signed_in(" from-key\n")
                .unwrap()
        }

        const ROWS: &str = "SELECT * FROM (VALUES
            (1::BIGINT, 1.5::DOUBLE, '=1+1', true, DATE '2026-01-02', TIMESTAMP '2026-01-02 06:00:00'),
            (2, NULL, NULL, NULL, NULL, NULL),
            (3, -0.25, '', false, DATE '1899-12-31', TIMESTAMP '1970-01-01 12:00:00'))
            v(id, amount, name, paid, day, seen)";

        #[test]
        fn a_new_sheet_holds_the_table_and_a_later_run_replaces_it() {
            let mut fake = Fake::default();
            let mut kept = BTreeMap::new();
            kept.insert((0, 0), json!({ "stringValue": "keep" }));
            fake.tabs.insert(
                i64::from(i32::MAX),
                Tab {
                    title: "Notes".into(),
                    rows: 1,
                    width: 1,
                    cells: kept.clone(),
                },
            );
            let (address, fake) = serve(fake);
            let mut google = google(&address);
            assert_eq!(google.replace(&table(ROWS), &config("Data")).unwrap(), 3);
            let grid = |fake: &Fake| -> Vec<Vec<Json>> {
                let tab = fake.tabs.values().find(|t| t.title == "Data").unwrap();
                let used = tab.cells.keys().map(|at| at.0 + 1).max().unwrap_or(0);
                (0..used)
                    .map(|r| {
                        (0..tab.width)
                            .map(|c| {
                                let value = tab.cells.get(&(r, c)).and_then(Json::as_object);
                                value.map_or(Json::Null, |v| v.values().next().unwrap().clone())
                            })
                            .collect()
                    })
                    .collect()
            };
            {
                let fake = fake.lock().unwrap();
                assert_eq!(
                    json!(grid(&fake)),
                    json!([
                        ["id", "amount", "name", "paid", "day", "seen"],
                        [1, 1.5, "=1+1", true, 46024, 46024.25],
                        [2, null, null, null, null, null],
                        [3, -0.25, "", false, 1, 25569.5],
                    ])
                );
                let tab = fake.tabs.values().find(|t| t.title == "Data").unwrap();
                assert_eq!(tab.cells[&(1, 2)], json!({ "stringValue": "=1+1" }));
                assert_eq!(fake.formats.len(), 2);
                assert_eq!(fake.updates, 1, "a small table is one request");
            }

            // Wider and longer than the sheet, in many requests; then shorter again.
            google.cells_per_request = 14;
            let longer = "SELECT i AS id, i * 2 AS b, 3 AS c, 4 AS d, 5 AS e, 6 AS f, 7 AS g \
                          FROM range(1, 8) r(i)";
            google.replace(&table(longer), &config("Data")).unwrap();
            {
                let fake = fake.lock().unwrap();
                let expected: Vec<Json> =
                    std::iter::once(json!(["id", "b", "c", "d", "e", "f", "g"]))
                        .chain((1..8).map(|i| json!([i, i * 2, 3, 4, 5, 6, 7])))
                        .collect();
                assert_eq!(json!(grid(&fake)), json!(expected));
                assert_eq!(fake.updates, 5);
            }
            google
                .replace(&table("SELECT 9 AS id WHERE false"), &config("Data"))
                .unwrap();
            let held = Arc::clone(&fake);
            let fake = fake.lock().unwrap();
            assert_eq!(grid(&fake).len(), 1, "the last run's rows are gone");
            drop(fake);
            let empty = table("SELECT DATE '2026-01-02' AS day WHERE false");
            assert_eq!(google.replace(&empty, &config("Empty")).unwrap(), 0);
            let fake = held.lock().unwrap();
            let notes = fake.tabs.values().find(|t| t.title == "Notes").unwrap();
            assert_eq!(notes.cells, kept, "no other sheet is touched");
        }

        #[test]
        fn a_sheet_added_between_the_read_and_the_write_is_no_clash() {
            let (address, fake) = serve(Fake {
                another_run_adds: true,
                ..Fake::default()
            });
            google(&address)
                .replace(&table(ROWS), &config("Data"))
                .unwrap();
            let fake = fake.lock().unwrap();
            let mut titles: Vec<&str> = fake.tabs.values().map(|t| t.title.as_str()).collect();
            titles.sort_unstable();
            assert_eq!(titles, ["Data", "Theirs"]);
        }

        #[test]
        fn a_refusal_gives_googles_reason_and_a_redirect_is_not_followed() {
            let (address, fake) = serve(Fake::default());
            let wrong = Google::new(&address, "unused").signed_in("other").unwrap();
            let refused = wrong
                .replace(&table(ROWS), &config("Data"))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("401: no such login"), "{refused}");
            assert!(!refused.contains("other"), "{refused}");

            let moved = Google::new(&format!("{address}/moved"), "unused")
                .signed_in("from-key")
                .unwrap()
                .replace(&table(ROWS), &config("Data"))
                .unwrap_err()
                .to_string();
            assert!(moved.contains("302"), "{moved}");
            assert_eq!(fake.lock().unwrap().assertion, "");
        }

        /// The key is made afresh with the `openssl` command, so none is kept here.
        #[test]
        fn a_service_account_key_is_exchanged_for_a_token() {
            let made = std::process::Command::new("openssl")
                .args([
                    "genpkey",
                    "-algorithm",
                    "RSA",
                    "-pkeyopt",
                    "rsa_keygen_bits:2048",
                ])
                .output()
                .expect("run openssl");
            assert!(made.status.success());
            let pem = String::from_utf8(made.stdout).unwrap();
            let key = json!({ "client_email": "arc@example.com", "private_key": pem }).to_string();
            let (address, fake) = serve(Fake::default());
            let google = Google::new(&address, &format!("{address}/token"))
                .signed_in(&key)
                .unwrap();
            google.replace(&table(ROWS), &config("Data")).unwrap();

            let assertion = fake.lock().unwrap().assertion.clone();
            let (claims, signature) = assertion.rsplit_once('.').unwrap();
            let der: String = pem.lines().filter(|l| !l.starts_with("---")).collect();
            let pair =
                ring::signature::RsaKeyPair::from_pkcs8(&STANDARD.decode(der).unwrap()).unwrap();
            ring::signature::UnparsedPublicKey::new(
                &ring::signature::RSA_PKCS1_2048_8192_SHA256,
                pair.public(),
            )
            .verify(
                claims.as_bytes(),
                &URL_SAFE_NO_PAD.decode(signature).unwrap(),
            )
            .expect("the signature is the key's own");
            let claims = claims.split_once('.').unwrap().1;
            let claims: Json =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(claims).unwrap()).unwrap();
            assert_eq!(claims["iss"], "arc@example.com");
            assert_eq!(claims["aud"], format!("{address}/token"));

            for unusable in [
                "{\"client_email\": \"a\"}",
                "{\"client_email\": \"a\", \"private_key\": \"hush\"}",
            ] {
                let refused = Google::new(&address, "unused")
                    .signed_in(unusable)
                    .err()
                    .unwrap()
                    .to_string();
                assert!(!refused.contains("hush"), "{refused}");
            }
        }
    }
}

/// What a step with this `with:` acts on, for the tests that hold the schema to it.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = GoogleSheetsWriteConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "spreadsheet": cfg.id(),
        "sheet": cfg.sheet,
        "credentials_env": cfg.credentials_env,
    }))
}

#[cfg(test)]
mod config_tests {
    use super::*;

    #[test]
    fn a_spreadsheet_is_named_by_id_or_address() {
        let id = |spreadsheet: &str| {
            let with = serde_yaml::from_str(&format!(
                "{{input: t, spreadsheet: '{spreadsheet}', sheet: S, credentials_env: KEY}}"
            ))
            .unwrap();
            GoogleSheetsWriteConfig::parse(&with)
                .ok()
                .map(|cfg| cfg.id().unwrap().to_string())
        };
        assert_eq!(id("aB3_-x").as_deref(), Some("aB3_-x"));
        assert_eq!(
            id("https://docs.google.com/spreadsheets/d/aB3/edit?gid=0#gid=0").as_deref(),
            Some("aB3")
        );
        for other in ["", "a/b", "a:batchUpdate", "https://example.com/d/a", "a?b"] {
            assert_eq!(id(other), None, "{other}");
        }
    }

    #[test]
    fn a_credential_in_the_manifest_is_refused_without_repeating_it() {
        let with = serde_yaml::from_str(
            "{input: t, spreadsheet: a, sheet: S, credentials_env: ya29.secret-token}",
        )
        .unwrap();
        let refused = GoogleSheetsWriteConfig::parse(&with)
            .unwrap_err()
            .to_string();
        assert!(refused.contains("credentials_env"), "{refused}");
        assert!(!refused.contains("ya29"), "{refused}");
    }
}

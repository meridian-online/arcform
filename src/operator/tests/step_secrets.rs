//! The secrets each operator may read, and the refusals when one is missing.

use super::*;

#[test]
fn op_context_secret_and_optional_secret_respect_step_scope() {
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([
        ("API_KEY".to_string(), "tok_12345678".to_string()),
        ("EMPTY_KEY".to_string(), String::new()),
    ]));
    let ctx = OpContext {
        dir: dir.path(),
        db_path: dir.path(),
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "test",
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
    };

    assert_eq!(ctx.secret("API_KEY").unwrap(), "tok_12345678");
    assert_eq!(ctx.optional_secret("API_KEY"), Some("tok_12345678"));
    // Empty string counts as unset.
    assert_eq!(ctx.optional_secret("EMPTY_KEY"), None);
    assert!(matches!(
        ctx.secret("EMPTY_KEY"),
        Err(Error::MissingSecret { env_var }) if env_var == "EMPTY_KEY"
    ));
    assert!(matches!(
        ctx.secret("OTHER_STEP_KEY"),
        Err(Error::MissingSecret { env_var }) if env_var == "OTHER_STEP_KEY"
    ));
    assert_eq!(ctx.optional_secret("OTHER_STEP_KEY"), None);

    // Default Operator::required_secrets returns empty.
    assert!(
        required_secrets_for("parquet_export@1", None)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn opendal_credential_kind_as_str_plan_schema_and_requirements() {
    assert_eq!(OpendalCredentialKind::S3.as_str(), "s3");
    assert_eq!(OpendalCredentialKind::R2.as_str(), "r2");
    assert_eq!(OpendalCredentialKind::Gcs.as_str(), "gcs");
    assert_eq!(OpendalCredentialKind::Azure.as_str(), "azure");
    assert_eq!(OpendalCredentialKind::Http.as_str(), "http");

    // `OpendalFetchConfig::parse` parses valid `s3` credential with `as_str() == "s3"`.
    let s3_with: Value = serde_yaml::from_str(
        r#"
from: s3://bucket/data.csv
to: data.csv
credential:
  type: s3
  region: ap-southeast-2
  env:
    key_id: AWS_KEY_ID
    secret: AWS_SECRET_KEY
"#,
    )
    .unwrap();
    let cfg = OpendalFetchConfig::parse(&s3_with).unwrap();
    assert_eq!(cfg.credential.as_ref().unwrap().kind.as_str(), "s3");

    // Validation errors name the credential type via `as_str()`.
    let bad_slot: Value = serde_yaml::from_str(
        r#"
from: r2://bucket/data.csv
to: data.csv
credential:
  type: r2
  account_id: acct123
  env:
    key_id: K
    secret: S
    bogus: X
"#,
    )
    .unwrap();
    let err = OpendalFetchConfig::parse(&bad_slot)
        .unwrap_err()
        .to_string();
    assert!(err.contains("`r2`"), "names kind in error: {err}");

    // `check_non_secret` rejects empty, control characters, and inline secrets.
    for bad in ["   ", "ap-south\neast-2", "https://user:pass@example.com"] {
        assert!(
            OpendalCredential::check_non_secret("opendal_fetch", "endpoint", bad).is_err(),
            "must refuse {bad:?}"
        );
    }

    // `with_schema` `oneOf` + `additionalProperties: false` via `check_against`.
    let schema = with_schema("opendal_fetch").unwrap();
    let mut faults = Vec::new();
    check_against(
        &schema,
        &serde_json::json!({
            "from": "s3://b/k.csv",
            "to": "k.csv",
            "credential": {
                "type": "s3",
                "env": { "key_id": "K", "secret": "S" },
                "unexpected_field": "nope"
            }
        }),
        "with",
        &mut faults,
    );
    assert!(
        faults
            .iter()
            .any(|f| f.message.contains("unexpected_field")),
        "expected specific branch fault for unknown field, got: {faults:?}"
    );
    let mut unknown_type_faults = Vec::new();
    check_against(
        &schema,
        &serde_json::json!({
            "from": "s3://b/k.csv",
            "to": "k.csv",
            "credential": {
                "type": "unknown_backend",
                "env": { "key_id": "K", "secret": "S" }
            }
        }),
        "with",
        &mut unknown_type_faults,
    );
    assert!(
        unknown_type_faults
            .iter()
            .any(|f| f.message.contains("does not match any supported variant")),
        "expected variant refusal without panic, got: {unknown_type_faults:?}"
    );

    // `group_kind`, `requirements`, and `required_secrets` across all credential kinds.
    let cases = [
        (
            "from: s3://b/k\nto: k\ncredential:\n  type: s3\n  env:\n    key_id: S3_K\n    secret: S3_S\n    region: S3_R\n",
            "s3_r2",
            vec![
                ("S3_K", true, true),
                ("S3_R", true, false),
                ("S3_S", true, true),
            ],
        ),
        (
            "from: gcs://b/k\nto: k\ncredential:\n  type: gcs\n  env:\n    credential: GCS_JSON\n",
            "gcs",
            vec![("GCS_JSON", true, true)],
        ),
        (
            "from: azblob://c/k\nto: k\ncredential:\n  type: azure\n  env:\n    connection_string: AZ_CONN\n",
            "azure",
            vec![("AZ_CONN", true, true)],
        ),
        (
            "from: https://example.com/k\nto: k\ncredential:\n  type: http\n  env:\n    username: HTTP_U\n    password: HTTP_P\n",
            "http_basic",
            vec![("HTTP_P", true, true), ("HTTP_U", true, false)],
        ),
        (
            "from: https://example.com/k\nto: k\ncredential:\n  type: http\n  env:\n    token: HTTP_TOK\n",
            "single",
            vec![("HTTP_TOK", true, true)],
        ),
    ];
    for (yaml, want_group, want_reqs) in cases {
        let with: Value = serde_yaml::from_str(yaml).unwrap();
        let reqs = OpendalFetch.required_secrets(&with).unwrap();
        assert_eq!(reqs.len(), want_reqs.len(), "{yaml}");
        for req in &reqs {
            assert_eq!(req.group_kind.as_deref(), Some(want_group), "{yaml}");
        }
        let got: Vec<(&str, bool, bool)> = reqs
            .iter()
            .map(|r| (r.env_var.as_str(), r.required, r.sensitive))
            .collect();
        assert_eq!(got, want_reqs, "{yaml}");
    }
}

#[test]
fn headers_env_validation_requirements_and_missing_secret_refusal() {
    let with: Value = serde_yaml::from_str(
        r#"
url: https://example.com/data.csv
out: data.csv
headers_env:
  Authorization:
    env: API_TOKEN
    prefix: "Bearer "
  X-Api-Key: EXTRA_KEY
"#,
    )
    .unwrap();
    let reqs = HttpFetch.required_secrets(&with).unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(|r| r.required && r.sensitive));
    let vars: Vec<&str> = reqs.iter().map(|r| r.env_var.as_str()).collect();
    assert_eq!(vars, vec!["API_TOKEN", "EXTRA_KEY"]);

    // Bare and detailed validation errors.
    let bad_env: Value = serde_yaml::from_str(
        "url: https://example.com/a\nout: a\nheaders_env:\n  Authorization: not-valid-var\n",
    )
    .unwrap();
    assert!(HttpFetchConfig::parse(&bad_env).is_err());

    let bad_prefix: Value = serde_yaml::from_str(
        "url: https://example.com/a\nout: a\nheaders_env:\n  Authorization:\n    env: API_TOKEN\n    prefix: \"Bearer\\r\\n\"\n",
    )
    .unwrap();
    assert!(HttpFetchConfig::parse(&bad_prefix).is_err());

    let literal_cookie: Value =
        serde_yaml::from_str("url: https://example.com/a\nout: a\nheaders:\n  Cookie: sid=123\n")
            .unwrap();
    assert!(HttpFetchConfig::parse(&literal_cookie).is_err());

    // `HttpFetch::run` / `OpendalFetch::run` fail immediately when a declared secret is missing.
    #[cfg(any(feature = "http-fetch", feature = "opendal"))]
    {
        let dir = tempfile::tempdir().unwrap();
        let env = HashMap::new();
        let ctx = OpContext {
            dir: dir.path(),
            db_path: dir.path(),
            env: &env,
            dotenv: no_dotenv(),
            timeout: None,
            cache: None,
            packs: HashMap::new(),
            step_name: "test",
            workspace_key: None,
            source_dir: dir.path(),
            force: false,
            publish: false,
            no_publish: false,
            offline: false,
            assets: crate::local_assets::run_plan::AssetRunOptions::default(),
            forwarded_secrets: &std::sync::Mutex::new(Vec::new()),
            rotated_secrets: None,
            secrets: ResolvedStepSecrets::empty(),
            strip_env: no_strip_env(),
            scrubber: no_scrubber(),
            parent_inputs: no_parent_inputs(),
            connection: None,
        };

        #[cfg(feature = "http-fetch")]
        {
            let err = HttpFetch.run(&with, &ctx).unwrap_err();
            assert!(
                matches!(err, Error::MissingSecret { ref env_var } if env_var == "API_TOKEN"),
                "expected MissingSecret for API_TOKEN, got: {err:?}"
            );
        }

        #[cfg(feature = "opendal")]
        {
            let od_with: Value = serde_yaml::from_str(
                r#"
from: https://example.com/data.csv
to: data.csv
credential:
  type: http
  env:
    token: OD_HTTP_TOKEN
"#,
            )
            .unwrap();
            let err = OpendalFetch.run(&od_with, &ctx).unwrap_err();
            assert!(
                matches!(err, Error::MissingSecret { ref env_var } if env_var == "OD_HTTP_TOKEN"),
                "expected MissingSecret for OD_HTTP_TOKEN, got: {err:?}"
            );
        }
    }
}

#[test]
fn dlt_auth_validation_resolved_json_invocation_and_literal_header_refusal() {
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let secrets = ResolvedStepSecrets::new(BTreeMap::from([
        ("DLT_TOK".to_string(), "tok_secret".to_string()),
        ("DLT_KEY".to_string(), "key_secret".to_string()),
        ("DLT_USER".to_string(), "alice".to_string()),
        ("DLT_PASS".to_string(), "pw_secret".to_string()),
        ("OAUTH_ID".to_string(), "cid".to_string()),
        ("OAUTH_SEC".to_string(), "csec".to_string()),
    ]));
    let ctx = OpContext {
        dir: dir.path(),
        db_path: dir.path(),
        env: &env,
        dotenv: no_dotenv(),
        timeout: None,
        cache: None,
        packs: HashMap::new(),
        step_name: "dlt",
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
    };

    let bearer = DltAuth::Bearer {
        token_env: "DLT_TOK".to_string(),
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(&bearer.resolved_json(&ctx).unwrap()).unwrap();
    assert_eq!(
        parsed,
        serde_json::json!({"type": "bearer", "token": "tok_secret"})
    );

    let missing_bearer = DltAuth::Bearer {
        token_env: "DLT_MISSING".to_string(),
    };
    assert!(matches!(
        missing_bearer.resolved_json(&ctx),
        Err(Error::MissingSecret { env_var }) if env_var == "DLT_MISSING"
    ));

    let api_key = DltAuth::ApiKey {
        name: "X-Key".to_string(),
        location: DltApiKeyLocation::Header,
        api_key_env: "DLT_KEY".to_string(),
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(&api_key.resolved_json(&ctx).unwrap()).unwrap();
    assert_eq!(parsed["location"], "header");
    assert_eq!(parsed["api_key"], "key_secret");

    let basic = DltAuth::HttpBasic {
        username_env: "DLT_USER".to_string(),
        password_env: "DLT_PASS".to_string(),
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(&basic.resolved_json(&ctx).unwrap()).unwrap();
    assert_eq!(parsed["username"], "alice");
    assert_eq!(parsed["password"], "pw_secret");

    let oauth = DltAuth::Oauth2ClientCredentials {
        access_token_url: "https://auth.example.com/token".to_string(),
        client_id_env: "OAUTH_ID".to_string(),
        client_secret_env: "OAUTH_SEC".to_string(),
        scope: Some("read:data".to_string()),
    };
    let parsed: serde_json::Value =
        serde_json::from_slice(&oauth.resolved_json(&ctx).unwrap()).unwrap();
    assert_eq!(parsed["client_id"], "cid");
    assert_eq!(parsed["scope"], "read:data");

    // Invalid env var name is refused.
    assert!(
        DltAuth::Bearer {
            token_env: "bad-var".to_string()
        }
        .validate()
        .is_err()
    );

    // Literal `Authorization` in `source.client.headers` is refused.
    let lit_hdr: Value = serde_yaml::from_str(
        r#"
source:
  client:
    base_url: https://api.example.com/
    headers:
      Authorization: "Bearer literal"
  resources:
    - items
out: items.parquet
"#,
    )
    .unwrap();
    assert!(DltConfig::parse(&lit_hdr).is_err());

    // `dlt_invocation` passes `--auth-file <path>` when provided.
    let ok_dlt: Value = serde_yaml::from_str(
        r#"
source:
  client:
    base_url: https://api.example.com/
  resources:
    - items
out: items.parquet
auth:
  type: bearer
  token_env: DLT_TOK
"#,
    )
    .unwrap();
    let cfg = DltConfig::parse(&ok_dlt).unwrap();
    let reqs = Dlt.required_secrets(&ok_dlt).unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].env_var, "DLT_TOK");
    let auth_path = dir.path().join("auth.json");
    let args = dlt_invocation(&cfg, dir.path(), Some(&auth_path)).unwrap();
    let pos = args
        .iter()
        .position(|a| a == "--auth-file")
        .expect("--auth-file present");
    assert_eq!(args[pos + 1], auth_path.display().to_string());
}

/// The runner refuses a step whose secret is not set before running it; `reconcile` holds
/// to that itself, rather than ask the service without the header. The folder holds no
/// database, so any later step of the run would fail with a different error.
#[cfg(feature = "http-fetch")]
#[test]
fn reconcile_refuses_a_header_whose_secret_is_not_set() {
    let dir = tempfile::tempdir().unwrap();
    let env = HashMap::new();
    let with: Value = serde_yaml::from_str(
        "{ input: a, output: b, column: c, service: 'http://127.0.0.1:1/', threshold: 1, \
         headers_env: { X-Api-Key: BANK_KEY } }",
    )
    .unwrap();
    let refused = resolve("reconcile@1")
        .unwrap()
        .run(&with, &test_ctx(dir.path(), &env));
    match refused {
        Err(Error::MissingSecret { env_var }) => assert_eq!(env_var, "BANK_KEY"),
        Err(other) => panic!("refused for another reason: {other}"),
        Ok(_) => panic!("the step ran without its secret"),
    }
}

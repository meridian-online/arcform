//! `encrypt_column@1` — deterministic authenticated column encryption and decryption
//! using RFC 5297 AES-256-SIV (`aes-siv`) with keys supplied through local secrets
//! management (`with.key_env`).
//!
//! Completes `shape.columns.hash_mask` beyond SQL `derive-column` (`sha256`, `md5`, `hash`,
//! string masking). Deterministic AEAD ensures repeated runs over identical inputs and keys
//! produce identical ciphertext bytes.

use aes_siv::{KeyInit, siv::Aes256Siv};
use base64::Engine as _;
use serde::Deserialize;
use serde_yaml::Value;
use sha2::{Digest, Sha256};

use crate::asset_kind::AssetKind;
use crate::engine::StepOutput;
use crate::error::{Error, Result};
use crate::operator::column_transform::{
    SourceColumnType, SourceValue, TableRewrite, TargetColumnType, TargetValue, rewrite_column,
    validate_column_name, validate_distinct_tables, validate_table_ref,
};
use crate::operator::{OpAssets, OpContext, Operator};
use crate::secrets::{SecretRequirement, is_env_var_name};

const NAME: &str = "encrypt_column";
const MIN_KEY_BYTES: usize = 16;
const MAC_DOMAIN: &[u8] = b"arcform:encrypt_column:v1:mac:";
const ENC_DOMAIN: &[u8] = b"arcform:encrypt_column:v1:enc:";

/// Direction of the cryptographic operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EncryptMode {
    #[default]
    Encrypt,
    Decrypt,
}

impl EncryptMode {
    #[cfg(test)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Encrypt => "encrypt",
            Self::Decrypt => "decrypt",
        }
    }
}

/// Ciphertext representation in the DuckDB table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CipherEncoding {
    #[default]
    Base64,
    Hex,
    Blob,
}

impl CipherEncoding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Base64 => "base64",
            Self::Hex => "hex",
            Self::Blob => "blob",
        }
    }
}

/// Plaintext SQL column type produced when `mode` is `decrypt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlaintextType {
    #[default]
    Varchar,
    Blob,
}

impl PlaintextType {
    #[cfg(test)]
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Varchar => "varchar",
            Self::Blob => "blob",
        }
    }
}

/// Typed `with:` configuration for `encrypt_column@1`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EncryptColumnConfig {
    /// Source table or view in the pipeline database.
    pub(crate) input: String,
    /// Destination table created or replaced in the pipeline database.
    pub(crate) output: String,
    /// Column of `input` to encrypt or decrypt.
    pub(crate) column: String,
    /// Optional output column name. Omitted, replaces `column` in place.
    #[serde(default, rename = "as")]
    pub(crate) as_col: Option<String>,
    /// Logical environment-variable name holding the encryption key (resolved through
    /// local secrets management; never stored in `arcform.yaml`).
    pub(crate) key_env: String,
    /// Whether to encrypt plaintext or decrypt ciphertext. Default: `encrypt`.
    #[serde(default)]
    pub(crate) mode: EncryptMode,
    /// Ciphertext representation (`base64`, `hex`, or `blob`). Default: `base64`.
    #[serde(default)]
    pub(crate) encoding: CipherEncoding,
    /// Output column type when `mode` is `decrypt` (`varchar` or `blob`). Default: `varchar`.
    #[serde(default)]
    pub(crate) plaintext_type: PlaintextType,
}

impl EncryptColumnConfig {
    pub(crate) fn parse(with: &Value) -> Result<Self> {
        let cfg: Self = serde_yaml::from_value(with.clone()).map_err(|e| {
            Error::ManifestValidation(format!("{NAME}: invalid `with:` config: {e}"))
        })?;
        validate_table_ref(NAME, "input", &cfg.input)?;
        validate_table_ref(NAME, "output", &cfg.output)?;
        validate_distinct_tables(NAME, &cfg.input, &cfg.output)?;
        validate_column_name(NAME, "column", &cfg.column)?;
        if let Some(ref as_col) = cfg.as_col {
            validate_column_name(NAME, "as", as_col)?;
        }
        if !is_env_var_name(&cfg.key_env) {
            return Err(Error::ManifestValidation(format!(
                "{NAME}: `key_env` must be a valid environment-variable name matching [A-Za-z_][A-Za-z0-9_]*"
            )));
        }
        Ok(cfg)
    }
}

/// Derive a 64-byte AES-256-SIV key (32-byte MAC subkey + 32-byte CTR encryption subkey)
/// deterministically from a secret string using domain-separated SHA-256.
fn derive_siv_key(raw_key: &str) -> [u8; 64] {
    let mut mac_hasher = Sha256::new();
    mac_hasher.update(MAC_DOMAIN);
    mac_hasher.update(raw_key.as_bytes());
    let mac_key = mac_hasher.finalize();

    let mut enc_hasher = Sha256::new();
    enc_hasher.update(ENC_DOMAIN);
    enc_hasher.update(raw_key.as_bytes());
    let enc_key = enc_hasher.finalize();

    let mut key = [0u8; 64];
    key[..32].copy_from_slice(&mac_key);
    key[32..].copy_from_slice(&enc_key);
    key
}

fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn decode_hex(s: &str) -> std::result::Result<Vec<u8>, ()> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err(());
    }
    let nibble = |b: u8| -> std::result::Result<u8, ()> {
        match b {
            b'0'..=b'9' => Ok(b - b'0'),
            b'a'..=b'f' => Ok(b - b'a' + 10),
            b'A'..=b'F' => Ok(b - b'A' + 10),
            _ => Err(()),
        }
    };
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for &[hi, lo] in bytes.as_chunks::<2>().0 {
        out.push((nibble(hi)? << 4) | nibble(lo)?);
    }
    Ok(out)
}

/// Operator `encrypt_column@1`.
pub(crate) struct EncryptColumn;

impl Operator for EncryptColumn {
    fn name(&self) -> &'static str {
        NAME
    }

    fn version(&self) -> semver::Version {
        semver::Version::new(1, 0, 0)
    }

    fn assets(&self, with: &Value) -> Result<OpAssets> {
        let cfg = EncryptColumnConfig::parse(with)?;
        let mut assets = OpAssets::default();
        assets.record_reads(cfg.input, AssetKind::Table);
        assets.record_produces(cfg.output, AssetKind::Table);
        Ok(assets)
    }

    fn required_secrets(&self, with: &Value) -> Result<Vec<SecretRequirement>> {
        let cfg = EncryptColumnConfig::parse(with)?;
        Ok(vec![SecretRequirement {
            env_var: cfg.key_env,
            slot: "encryption_key".to_string(),
            group_kind: None,
            required: true,
            sensitive: true,
        }])
    }

    fn run(&self, with: &Value, ctx: &OpContext) -> Result<StepOutput> {
        let cfg = EncryptColumnConfig::parse(with)?;
        let raw_key = ctx.secret(&cfg.key_env)?;
        if raw_key.len() < MIN_KEY_BYTES {
            return Err(Error::StepFailed {
                step: String::new(),
                code: 1,
                stderr: format!(
                    "{NAME}: secret '{}' must be at least {MIN_KEY_BYTES} bytes",
                    cfg.key_env
                ),
            });
        }
        let siv_key = derive_siv_key(raw_key);
        let mut cipher = Aes256Siv::new(&siv_key.into());

        let mode = cfg.mode;
        let encoding = cfg.encoding;
        let plaintext_type = cfg.plaintext_type;

        let target_type = match mode {
            EncryptMode::Encrypt => match encoding {
                CipherEncoding::Base64 | CipherEncoding::Hex => TargetColumnType::Varchar,
                CipherEncoding::Blob => TargetColumnType::Blob,
            },
            EncryptMode::Decrypt => match plaintext_type {
                PlaintextType::Varchar => TargetColumnType::Varchar,
                PlaintextType::Blob => TargetColumnType::Blob,
            },
        };

        rewrite_column(
            TableRewrite {
                op: NAME,
                db_path: ctx.db_path,
                input: &cfg.input,
                output: &cfg.output,
            },
            &cfg.column,
            cfg.as_col.as_deref(),
            |matched_col, duck_type| {
                let upper = duck_type.to_ascii_uppercase();
                match mode {
                    EncryptMode::Encrypt => match upper.as_str() {
                        "VARCHAR" => Ok(SourceColumnType::Varchar),
                        "BLOB" => Ok(SourceColumnType::Blob),
                        _ => Err(format!(
                            "column '{matched_col}' has type '{duck_type}', expected VARCHAR or BLOB for `mode: encrypt` \
                             (cast the column to VARCHAR or BLOB first)"
                        )),
                    },
                    EncryptMode::Decrypt => match encoding {
                        CipherEncoding::Base64 | CipherEncoding::Hex => {
                            if upper == "VARCHAR" {
                                Ok(SourceColumnType::Varchar)
                            } else {
                                Err(format!(
                                    "column '{matched_col}' has type '{duck_type}', expected VARCHAR for `mode: decrypt` \
                                     with `encoding: {}`",
                                    encoding.as_str()
                                ))
                            }
                        }
                        CipherEncoding::Blob => {
                            if upper == "BLOB" {
                                Ok(SourceColumnType::Blob)
                            } else {
                                Err(format!(
                                    "column '{matched_col}' has type '{duck_type}', expected BLOB for `mode: decrypt` \
                                     with `encoding: blob`"
                                ))
                            }
                        }
                    },
                }
            },
            target_type,
            |row_idx, cell| match mode {
                EncryptMode::Encrypt => encrypt_cell(&mut cipher, cell, encoding, row_idx),
                EncryptMode::Decrypt => {
                    decrypt_cell(&mut cipher, cell, encoding, plaintext_type, row_idx)
                }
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

fn encrypt_cell(
    cipher: &mut Aes256Siv,
    cell: SourceValue,
    encoding: CipherEncoding,
    row_idx: usize,
) -> std::result::Result<TargetValue, String> {
    let plaintext: Option<&[u8]> = match &cell {
        SourceValue::Varchar(None) | SourceValue::Blob(None) => None,
        SourceValue::Varchar(Some(s)) => Some(s.as_bytes()),
        SourceValue::Blob(Some(b)) => Some(b.as_slice()),
    };
    let Some(pt) = plaintext else {
        return Ok(match encoding {
            CipherEncoding::Base64 | CipherEncoding::Hex => TargetValue::Varchar(None),
            CipherEncoding::Blob => TargetValue::Blob(None),
        });
    };
    let no_ad: [&[u8]; 0] = [];
    let ct = cipher
        .encrypt(no_ad, pt)
        .map_err(|_| format!("encryption failed at row {row_idx}"))?;
    Ok(match encoding {
        CipherEncoding::Base64 => {
            TargetValue::Varchar(Some(base64::engine::general_purpose::STANDARD.encode(&ct)))
        }
        CipherEncoding::Hex => TargetValue::Varchar(Some(encode_hex(&ct))),
        CipherEncoding::Blob => TargetValue::Blob(Some(ct)),
    })
}

fn decrypt_cell(
    cipher: &mut Aes256Siv,
    cell: SourceValue,
    encoding: CipherEncoding,
    plaintext_type: PlaintextType,
    row_idx: usize,
) -> std::result::Result<TargetValue, String> {
    let ciphertext: Option<Vec<u8>> = match cell {
        SourceValue::Varchar(None) | SourceValue::Blob(None) => None,
        SourceValue::Varchar(Some(s)) => match encoding {
            CipherEncoding::Base64 => Some(
                base64::engine::general_purpose::STANDARD
                    .decode(s.as_bytes())
                    .map_err(|_| format!("invalid base64 ciphertext at row {row_idx}"))?,
            ),
            CipherEncoding::Hex => Some(
                decode_hex(&s).map_err(|_| format!("invalid hex ciphertext at row {row_idx}"))?,
            ),
            CipherEncoding::Blob => {
                return Err(format!("internal encoding mismatch at row {row_idx}"));
            }
        },
        SourceValue::Blob(Some(b)) => Some(b),
    };

    let Some(ct) = ciphertext else {
        return Ok(match plaintext_type {
            PlaintextType::Varchar => TargetValue::Varchar(None),
            PlaintextType::Blob => TargetValue::Blob(None),
        });
    };

    let no_ad: [&[u8]; 0] = [];
    let pt = cipher.decrypt(no_ad, &ct).map_err(|_| {
        format!("decryption failed at row {row_idx} (wrong key or corrupted ciphertext)")
    })?;

    match plaintext_type {
        PlaintextType::Varchar => {
            let text = String::from_utf8(pt).map_err(|_| {
                format!(
                    "decrypted bytes at row {row_idx} are not valid UTF-8 \
                     (set `plaintext_type: blob` for binary data)"
                )
            })?;
            Ok(TargetValue::Varchar(Some(text)))
        }
        PlaintextType::Blob => Ok(TargetValue::Blob(Some(pt))),
    }
}

/// Deterministic plan emitted for the operator schema-agreement test suite.
#[cfg(test)]
pub(crate) fn plan(with: &Value) -> Result<serde_json::Value> {
    let cfg = EncryptColumnConfig::parse(with)?;
    Ok(serde_json::json!({
        "input": cfg.input,
        "output": cfg.output,
        "column": cfg.column,
        "as": cfg.as_col,
        "key_env": cfg.key_env,
        "mode": cfg.mode.as_str(),
        "encoding": cfg.encoding.as_str(),
        "plaintext_type": cfg.plaintext_type.as_str(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_siv_is_deterministic_and_authenticated() {
        let key1 = derive_siv_key("test-encryption-key-0123456789");
        let key2 = derive_siv_key("different-encryption-key-98765");
        let mut c1 = Aes256Siv::new(&key1.into());
        let mut c1_again = Aes256Siv::new(&key1.into());
        let mut c2 = Aes256Siv::new(&key2.into());

        let ct_a = encrypt_cell(
            &mut c1,
            SourceValue::Varchar(Some("alice@example.com".into())),
            CipherEncoding::Base64,
            1,
        )
        .unwrap();
        let ct_b = encrypt_cell(
            &mut c1_again,
            SourceValue::Varchar(Some("alice@example.com".into())),
            CipherEncoding::Base64,
            1,
        )
        .unwrap();
        assert_eq!(ct_a, ct_b, "AES-SIV encryption must be deterministic");

        let TargetValue::Varchar(Some(encoded)) = ct_a else {
            panic!("expected base64 VARCHAR");
        };
        assert_ne!(encoded, "alice@example.com");

        // Round-trip decrypt with matching key
        let pt = decrypt_cell(
            &mut c1,
            SourceValue::Varchar(Some(encoded.clone())),
            CipherEncoding::Base64,
            PlaintextType::Varchar,
            1,
        )
        .unwrap();
        assert_eq!(pt, TargetValue::Varchar(Some("alice@example.com".into())));

        // Wrong key must fail without echoing key or plaintext
        let err = decrypt_cell(
            &mut c2,
            SourceValue::Varchar(Some(encoded)),
            CipherEncoding::Base64,
            PlaintextType::Varchar,
            7,
        )
        .unwrap_err();
        assert!(err.contains("row 7") && err.contains("wrong key"), "{err}");
        assert!(!err.contains("alice@example.com"));
        assert!(!err.contains("different-encryption-key"));
    }

    #[test]
    fn hex_decoding_inverts_encoding_and_refuses_odd_or_non_hex_input() {
        let bytes = [0x00, 0x0f, 0xa5, 0xff];
        assert_eq!(decode_hex(&encode_hex(&bytes)), Ok(bytes.to_vec()));
        assert_eq!(decode_hex("A5fF"), Ok(vec![0xa5, 0xff]));
        assert_eq!(decode_hex(""), Ok(vec![]));
        assert_eq!(decode_hex("abc"), Err(()));
        assert_eq!(decode_hex("zz"), Err(()));
    }

    #[test]
    fn empty_string_and_null_stay_distinct() {
        let key = derive_siv_key("test-encryption-key-0123456789");
        let mut cipher = Aes256Siv::new(&key.into());

        let enc_empty = encrypt_cell(
            &mut cipher,
            SourceValue::Varchar(Some(String::new())),
            CipherEncoding::Hex,
            1,
        )
        .unwrap();
        let TargetValue::Varchar(Some(hex_ct)) = enc_empty else {
            panic!("empty string must encrypt to non-null hex ciphertext");
        };
        assert_eq!(hex_ct.len(), 32, "16-byte SIV tag = 32 hex chars");

        let dec_empty = decrypt_cell(
            &mut cipher,
            SourceValue::Varchar(Some(hex_ct)),
            CipherEncoding::Hex,
            PlaintextType::Varchar,
            1,
        )
        .unwrap();
        assert_eq!(dec_empty, TargetValue::Varchar(Some(String::new())));

        let enc_null = encrypt_cell(
            &mut cipher,
            SourceValue::Varchar(None),
            CipherEncoding::Hex,
            2,
        )
        .unwrap();
        assert_eq!(enc_null, TargetValue::Varchar(None));
    }

    #[test]
    fn config_validates_key_env_without_echoing_bad_value() {
        let bad: Value = serde_yaml::from_str(
            "input: a\noutput: b\ncolumn: email\nkey_env: sk-literal-secret-value\n",
        )
        .unwrap();
        let err = EncryptColumnConfig::parse(&bad).unwrap_err().to_string();
        assert!(err.contains("key_env"), "{err}");
        assert!(
            !err.contains("sk-literal-secret-value"),
            "must never echo rejected key_env value: {err}"
        );
    }

    #[test]
    fn required_secrets_declares_encryption_key_slot() {
        let with: Value = serde_yaml::from_str(
            "input: customers\noutput: customers_enc\ncolumn: email\nkey_env: PII_KEY\n",
        )
        .unwrap();
        let reqs = EncryptColumn.required_secrets(&with).unwrap();
        assert_eq!(
            reqs,
            vec![SecretRequirement {
                env_var: "PII_KEY".to_string(),
                slot: "encryption_key".to_string(),
                group_kind: None,
                required: true,
                sensitive: true,
            }]
        );
    }
}

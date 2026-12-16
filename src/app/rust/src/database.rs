// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The database `/ride` queries: its connection details from the secret, and the query.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use anyhow::bail;
use rustls::pki_types::{CertificateDer, pem::PemObject};
use serde::Deserialize;
use tokio_postgres::config::SslMode;

/// The connection string's `Timeout=2` (Npgsql's connect timeout).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// Npgsql's default command timeout.
pub const QUERY_TIMEOUT: Duration = Duration::from_secs(30);

/// The fields of the RDS-generated secret the app uses.
#[derive(Clone, PartialEq, Deserialize)]
pub struct Database {
    pub host: String,
    #[serde(deserialize_with = "port")]
    pub port: u16,
    pub username: String,
    pub password: String,
    pub dbname: String,
}

impl std::fmt::Debug for Database {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never the password.
        write!(f, "Database {{ host: {:?}, port: {}, username: {:?}, dbname: {:?} }}", self.host, self.port, self.username, self.dbname)
    }
}

/// Replaces each occurrence of `word` not inside a longer identifier (`postgres` in
/// `tokio_postgres` or `postgresql` stays).
fn replace_whole(text: &str, word: &str, with: &str) -> String {
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(word) {
        let before = rest[..at].chars().next_back();
        let after = rest[at + word.len()..].chars().next();
        out.push_str(&rest[..at]);
        if before.is_some_and(is_ident) || after.is_some_and(is_ident) {
            out.push_str(word);
        } else {
            out.push_str(with);
        }
        rest = &rest[at + word.len()..];
    }
    out.push_str(rest);
    out
}

/// RDS writes the port as a number; a hand-made secret may hold a string.
fn port<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u16, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Number(u16),
        Text(String),
    }
    match Port::deserialize(d)? {
        Port::Number(n) => Ok(n),
        Port::Text(s) => s.trim().parse().map_err(serde::de::Error::custom),
    }
}

impl Database {
    /// The secret's fields. A malformed secret's error says where, never what: serde's message
    /// can quote a value (a numeric password), so only its category and position are kept.
    pub fn from_secret(secret: &str) -> anyhow::Result<Self> {
        serde_json::from_str(secret).map_err(|e| {
            anyhow::anyhow!(
                "the secret isn't the database's (host, port, username, password, dbname): {:?} error at line {} column {}",
                e.classify(),
                e.line(),
                e.column()
            )
        })
    }

    /// `text` with the username and password replaced: an error from the server can name the user
    /// (`password authentication failed for user "..."`); the host and port may stay.
    pub fn redact(&self, text: &str) -> String {
        let mut out = text.to_string();
        // The longer first, so a password containing the username is replaced whole.
        let mut secrets = [self.password.as_str(), self.username.as_str()];
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        for secret in secrets.into_iter().filter(|s| !s.is_empty()) {
            out = replace_whole(&out, secret, "<redacted>");
        }
        out
    }

    /// `SELECT tablename FROM pg_tables` on a new connection (the C# app opened one per request),
    /// over TLS with the server's certificate verified (`tls`).
    pub async fn table_names(&self, tls: &Arc<rustls::ClientConfig>) -> anyhow::Result<Vec<String>> {
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.host)
            .port(self.port)
            .user(&self.username)
            .password(&self.password)
            .dbname(&self.dbname)
            .connect_timeout(CONNECT_TIMEOUT)
            // TLS or no connection (the C# app's Npgsql default, Prefer, fell back to plain text
            // and trusted any certificate).
            .ssl_mode(SslMode::Require);
        let tls = tokio_postgres_rustls::MakeRustlsConnect::new(rustls::ClientConfig::clone(tls));
        let query = async {
            let (client, connection) =
                config.connect(tls).await.with_context(|| format!("Failed to connect to {}:{}", self.host, self.port))?;
            let driver = tokio::spawn(connection);
            let rows = client.query("SELECT tablename FROM pg_tables", &[]).await.context("the query failed")?;
            drop(client);
            let _ = driver.await;
            rows.iter().map(|row| row.try_get::<_, String>(0).context("a table name isn't text")).collect()
        };
        tokio::time::timeout(QUERY_TIMEOUT, query).await.context("the query timed out")?
    }
}

/// Where the image keeps the RDS certificate authorities (`src/app/rust/Dockerfile` downloads
/// AWS's global bundle at build time); `DB_CA_BUNDLE` points elsewhere (tests).
pub const DEFAULT_CA_BUNDLE: &str = "/etc/ssl/certs/rds-global-bundle.pem";

/// The TLS client the database connections use: only the certificate authorities in `bundle`
/// (PEM) are trusted, and the server's name is checked against the secret's host.
pub fn tls_config(bundle: &[u8]) -> anyhow::Result<Arc<rustls::ClientConfig>> {
    let mut roots = rustls::RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(bundle) {
        roots.add(cert.context("a certificate in the bundle isn't valid PEM")?).context("a certificate in the bundle was refused")?;
    }
    if roots.is_empty() {
        bail!("the bundle holds no certificate");
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    Ok(Arc::new(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("TLS versions")?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A CA that signs nothing, as a bundle.
    pub(crate) fn test_tls() -> Arc<rustls::ClientConfig> {
        let ca = rcgen::generate_simple_self_signed(vec!["contract-ca".into()]).unwrap();
        tls_config(ca.cert.pem().as_bytes()).unwrap()
    }

    #[test]
    fn a_bundle_without_certificates_is_refused() {
        assert!(tls_config(b"").is_err());
        assert!(tls_config(b"not a certificate").is_err());
    }

    #[test]
    fn the_rds_global_bundle_shape_loads() {
        // Two CAs back to back, as AWS's bundle concatenates them.
        let a = rcgen::generate_simple_self_signed(vec!["a".into()]).unwrap().cert.pem();
        let b = rcgen::generate_simple_self_signed(vec!["b".into()]).unwrap().cert.pem();
        assert!(tls_config(format!("{a}{b}").as_bytes()).is_ok());
    }

    #[test]
    fn reads_the_rds_secret_with_a_numeric_or_text_port() {
        let rds = r#"{"engine":"postgres","host":"db.example","port":5432,"username":"postgres","password":"p","dbname":"workshop","dbClusterIdentifier":"c"}"#;
        assert_eq!(Database::from_secret(rds).unwrap().port, 5432);
        let text = r#"{"host":"db","port":"5433","username":"u","password":"p","dbname":"d"}"#;
        assert_eq!(Database::from_secret(text).unwrap().port, 5433);
        assert!(Database::from_secret(r#"{"host":"db"}"#).is_err());
    }

    #[test]
    fn a_malformed_secrets_error_never_quotes_its_values() {
        let error = Database::from_secret(r#"{"host":"db","port":5432,"username":"u","password":123456789,"dbname":"d"}"#).unwrap_err();
        assert!(!format!("{error:#}").contains("123456789"), "{error:#}");
    }

    #[test]
    fn redacts_the_username_and_password_but_keeps_the_host() {
        let db = Database {
            host: "db.cluster-x.us-east-2.rds.amazonaws.com".into(),
            port: 5432,
            username: "postgres".into(),
            password: "s3cret-postgres".into(),
            dbname: "d".into(),
        };
        let text = "Failed to connect to db.cluster-x.us-east-2.rds.amazonaws.com:5432: db error: FATAL: password authentication failed for user \"postgres\" (s3cret-postgres) in tokio_postgres";
        assert_eq!(
            db.redact(text),
            "Failed to connect to db.cluster-x.us-east-2.rds.amazonaws.com:5432: db error: FATAL: password authentication failed for user \"<redacted>\" (<redacted>) in tokio_postgres"
        );
    }

    #[test]
    fn debug_never_shows_the_password() {
        let db = Database::from_secret(r#"{"host":"db","port":5432,"username":"u","password":"hunter2","dbname":"d"}"#).unwrap();
        assert!(!format!("{db:?}").contains("hunter2"));
    }

    #[tokio::test]
    async fn an_unreachable_database_fails_with_its_address() {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let db = Database { host: "127.0.0.1".into(), port, username: "u".into(), password: "p".into(), dbname: "d".into() };
        let error = db.table_names(&test_tls()).await.unwrap_err();
        assert!(format!("{error:#}").starts_with(&format!("Failed to connect to 127.0.0.1:{port}")), "{error:#}");
    }
}

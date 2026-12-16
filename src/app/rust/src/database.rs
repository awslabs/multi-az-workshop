// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

//! The database `/ride` queries: its connection details from the secret, and the query.

use std::{sync::Arc, time::Duration};

use anyhow::Context;
use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    pki_types::{CertificateDer, ServerName, UnixTime},
};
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
    pub fn from_secret(secret: &str) -> anyhow::Result<Self> {
        serde_json::from_str(secret).context("the secret isn't the database's (host, port, username, password, dbname)")
    }

    /// `SELECT tablename FROM pg_tables` on a new connection (the C# app opened one per request).
    pub async fn table_names(&self) -> anyhow::Result<Vec<String>> {
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.host)
            .port(self.port)
            .user(&self.username)
            .password(&self.password)
            .dbname(&self.dbname)
            .connect_timeout(CONNECT_TIMEOUT)
            // Npgsql's default, as the C# app had it: TLS when the server offers it.
            .ssl_mode(SslMode::Prefer);
        let tls = tokio_postgres_rustls::MakeRustlsConnect::new(tls_config());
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

/// Encrypts without verifying the server's certificate: Npgsql's `Prefer`, what the C# app did
/// (the RDS certificate authority isn't in a public trust store).
fn tls_config() -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs supports the default TLS versions")
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AcceptAnyCertificate(provider)))
        .with_no_client_auth()
}

#[derive(Debug)]
struct AcceptAnyCertificate(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_rds_secret_with_a_numeric_or_text_port() {
        let rds = r#"{"engine":"postgres","host":"db.example","port":5432,"username":"postgres","password":"p","dbname":"workshop","dbClusterIdentifier":"c"}"#;
        assert_eq!(Database::from_secret(rds).unwrap().port, 5432);
        let text = r#"{"host":"db","port":"5433","username":"u","password":"p","dbname":"d"}"#;
        assert_eq!(Database::from_secret(text).unwrap().port, 5433);
        assert!(Database::from_secret(r#"{"host":"db"}"#).is_err());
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
        let error = db.table_names().await.unwrap_err();
        assert!(format!("{error:#}").starts_with(&format!("Failed to connect to 127.0.0.1:{port}")), "{error:#}");
    }
}

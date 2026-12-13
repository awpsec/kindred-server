//! Socket targets for an existing HTTPS origin. The installation ID distinguishes
//! servers behind a shared origin. Clients still have to verify that origin's TLS.
use crate::{db, runtime::Shared};
use axum::{Extension, Json, extract::State, response::IntoResponse};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{net::SocketAddr, path::Path};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

const ROUTES: &str = "/run/kindred-routes/routes.json";
const MAX_BYTES: usize = 16 * 1024;
const MAX_TARGETS: usize = 16;
const MAX_AGE_SECONDS: i64 = 120;

#[derive(Clone, Copy)]
pub(crate) struct ServerId(pub Uuid);

impl ServerId {
    // The registry is shared across accounts. A server without profiles has
    // only one database and stores its installation ID in the settings table.
    pub fn registry(db: &Connection) -> anyhow::Result<Self> {
        db.execute(
            "INSERT OR IGNORE INTO controls(key,value) VALUES('connection_server_id',?)",
            [db::id()],
        )?;
        Self::read(
            db,
            "SELECT value FROM controls WHERE key='connection_server_id'",
        )
    }

    pub fn standalone(db: &Connection) -> anyhow::Result<Self> {
        db.execute(
            "INSERT OR IGNORE INTO settings(key,value) VALUES('_connection_server_id',?)",
            [json!(db::id()).to_string()],
        )?;
        Self::read(
            db,
            "SELECT json_extract(value,'$') FROM settings WHERE key='_connection_server_id'",
        )
    }

    fn read(db: &Connection, sql: &str) -> anyhow::Result<Self> {
        let value: String = db.query_row(sql, [], |row| row.get(0))?;
        let id = Uuid::parse_str(&value)?;
        anyhow::ensure!(
            id.get_version_num() == 4 && id.get_variant() == uuid::Variant::RFC4122,
            "Invalid Kindred installation ID"
        );
        Ok(Self(id))
    }
}

pub(crate) async fn health(Extension(id): Extension<ServerId>) -> impl IntoResponse {
    (
        [("x-kindred-server-id", id.0.to_string())],
        Json(json!({"status":"ok"})),
    )
}

#[derive(Deserialize)]
struct HostRoutes {
    origin: String,
    updated: i64,
    addresses: Vec<String>,
}

async fn host_routes(path: &Path) -> Option<HostRoutes> {
    let info = tokio::fs::symlink_metadata(path).await.ok()?;
    if !info.is_file() || info.len() > MAX_BYTES as u64 {
        return None;
    }
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > MAX_BYTES {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn private_target(address: &SocketAddr) -> bool {
    address.port() != 0
        && match address {
            SocketAddr::V4(addr) => {
                let [a, b, ..] = addr.ip().octets();
                addr.ip().is_private() || (a == 100 && (64..=127).contains(&b))
            }
            SocketAddr::V6(addr) => {
                addr.scope_id() == 0 && addr.ip().segments()[0] & 0xfe00 == 0xfc00
            }
        }
}

fn addresses(
    origin: &str,
    now: i64,
    host: Option<HostRoutes>,
    configured: Option<&str>,
) -> Vec<SocketAddr> {
    let host = host.filter(|routes| {
        routes.origin == origin
            && (0..=MAX_AGE_SECONDS).contains(&now.saturating_sub(routes.updated))
    });
    let configured = configured
        .filter(|text| text.len() <= MAX_BYTES)
        .and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .unwrap_or_default();
    let mut result = Vec::new();
    for text in configured
        .into_iter()
        .chain(host.into_iter().flat_map(|routes| routes.addresses))
    {
        let Ok(addr) = text.parse::<SocketAddr>() else {
            continue;
        };
        if private_target(&addr) && !result.contains(&addr) {
            result.push(addr);
            if result.len() == MAX_TARGETS {
                break;
            }
        }
    }
    result
}

pub(crate) async fn inventory(
    State(app): State<Shared>,
    Extension(id): Extension<ServerId>,
) -> Json<Value> {
    // Use the same serialization as the desktop, including default ports and
    // the optional trailing slash accepted by server configuration.
    let origin = reqwest::Url::parse(&app.config.public_url)
        .map(|url| url.origin().ascii_serialization())
        .unwrap_or_default();
    let targets = if origin.starts_with("https://") {
        let host = host_routes(Path::new(ROUTES)).await;
        let configured = std::env::var("KINDRED_ROUTE_TARGETS").ok();
        addresses(&origin, db::now(), host, configured.as_deref())
    } else {
        Vec::new()
    };
    Json(json!({"origin": origin, "server_id": id.0, "addresses": targets}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, runtime::App, web};
    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    const ORIGIN: &str = "https://kindred.example:9446";

    #[test]
    fn allows_only_private_numeric_socket_addresses() {
        let targets = addresses(
            ORIGIN,
            1000,
            None,
            Some(
                r#"[
                "10.1.2.3:1","172.16.0.1:2","172.31.255.254:3","192.168.0.9:4",
                "100.64.0.1:5","100.127.0.1:6","[fc00::1]:7","[fdff::1]:65535",
                "172.15.0.1:2","172.32.0.1:3","100.63.0.1:5","100.128.0.1:6",
                "127.0.0.1:9","0.0.0.0:9","10.0.0.1:0","192.168.1.1","169.254.1.1:9",
                "192.0.2.2:9","localhost:9","example.org:9","[::1]:9","[::]:9",
                "[fe80::1]:9","[fd00::1%1]:9","[::ffff:10.0.0.1]:9","[2001:db8::1]:9"
            ]"#,
            ),
        );
        assert_eq!(
            json!(targets),
            json!([
                "10.1.2.3:1",
                "172.16.0.1:2",
                "172.31.255.254:3",
                "192.168.0.9:4",
                "100.64.0.1:5",
                "100.127.0.1:6",
                "[fc00::1]:7",
                "[fdff::1]:65535"
            ])
        );
        assert!(addresses(ORIGIN, 1000, None, Some("10.0.0.1:9446")).is_empty());
    }

    #[test]
    fn host_routes_require_exact_origin_and_recent_timestamp() {
        let host = |origin: &str, updated| {
            Some(HostRoutes {
                origin: origin.into(),
                updated,
                addresses: vec!["10.0.0.1:443".into(), "8.8.8.8:443".into()],
            })
        };
        assert_eq!(addresses(ORIGIN, 1000, host(ORIGIN, 880), None).len(), 1);
        assert_eq!(addresses(ORIGIN, 1000, host(ORIGIN, 1000), None).len(), 1);
        for invalid in [
            host("https://kindred.example:9446/", 1000),
            host("http://kindred.example:9446", 1000),
            host("https://other.example:9446", 1000),
            host(ORIGIN, 879),
            host(ORIGIN, 1001),
            host(ORIGIN, i64::MIN),
            host(ORIGIN, i64::MAX),
        ] {
            assert!(addresses(ORIGIN, 1000, invalid, None).is_empty());
        }
    }

    #[test]
    fn targets_are_deduplicated_and_capped_across_sources() {
        let host = HostRoutes {
            origin: ORIGIN.into(),
            updated: 1000,
            addresses: std::iter::once("[fd00:0::1]:443".into())
                .chain((1..=30).map(|i| format!("192.168.0.{i}:9446")))
                .collect(),
        };
        let targets = addresses(
            ORIGIN,
            1000,
            Some(host),
            Some(r#"["[fd00::1]:443","[fd00::1]:443"]"#),
        );
        assert_eq!(targets.len(), 16);
        assert_eq!(targets[0].to_string(), "[fd00::1]:443");
        assert_eq!(targets[15].to_string(), "192.168.0.15:9446");
    }

    #[tokio::test]
    async fn host_file_is_optional_bounded_and_reread() {
        let path = std::env::temp_dir().join(format!("kindred-routes-{}.json", db::id()));
        assert!(host_routes(&path).await.is_none());
        std::fs::write(
            &path,
            json!({"origin":ORIGIN,"updated":1000,"addresses":["10.0.0.1:9446"]}).to_string(),
        )
        .unwrap();
        assert_eq!(
            json!(addresses(ORIGIN, 1001, host_routes(&path).await, None)),
            json!(["10.0.0.1:9446"])
        );
        std::fs::write(&path, b"{}").unwrap();
        assert!(host_routes(&path).await.is_none());
        std::fs::write(&path, vec![b' '; MAX_BYTES + 1]).unwrap();
        assert!(host_routes(&path).await.is_none());
        std::fs::remove_file(&path).unwrap();
    }

    #[tokio::test]
    async fn standalone_health_matches_protected_inventory_after_restart() {
        let root = std::env::temp_dir().join(format!("kindred-connection-{}", db::id()));
        let config = Config {
            database: root.join("kindred.db").to_string_lossy().into_owned(),
            public_url: format!("{ORIGIN}/"),
            allowed_origins: vec!["https://10.1.2.3:443".into()],
            ..Config::default()
        };
        let mut first = None;
        for _ in 0..2 {
            let router = web::router(App::open(config.clone(), "test-token".into()).unwrap());
            let health = router
                .clone()
                .oneshot(
                    Request::builder()
                        .uri("/health")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(health.status(), StatusCode::OK);
            assert_eq!(health.headers()["cache-control"], "no-store");
            let id = health.headers()["x-kindred-server-id"]
                .to_str()
                .unwrap()
                .parse::<Uuid>()
                .unwrap();
            assert_eq!(id.get_version_num(), 4);
            assert_eq!(*first.get_or_insert(id), id);
            assert_eq!(
                serde_json::from_slice::<Value>(&to_bytes(health.into_body(), 1024).await.unwrap())
                    .unwrap(),
                json!({"status":"ok"})
            );
            for (token, expected) in [
                ("wrong", StatusCode::UNAUTHORIZED),
                ("test-token", StatusCode::OK),
            ] {
                let response = router
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri("/api/connection-routes")
                            .header("authorization", format!("Bearer {token}"))
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(response.status(), expected);
                if expected == StatusCode::OK {
                    let body: Value = serde_json::from_slice(
                        &to_bytes(response.into_body(), 4096).await.unwrap(),
                    )
                    .unwrap();
                    assert_eq!(body["origin"], ORIGIN);
                    assert_eq!(body["server_id"], id.to_string());
                    assert!(body["addresses"].is_array());
                }
            }
        }
        std::fs::remove_dir_all(root).unwrap();
    }
}

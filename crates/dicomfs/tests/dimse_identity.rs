//! User Identity Negotiation of the DIMSE backend against the scripted server.

#[allow(
    dead_code,
    reason = "these tests use only a part of the scripted server"
)]
mod scp;

use std::time::Duration;

use dicomfs::dimse::{Config, ConfigError, Dimse, Identity, Tls};
use dicomfs::domain::{Backend, BackendError, StudyQuery};
use scp::{AE_TITLE, Claim, Plan, Scp};

fn config(host: &str, port: u16, identity: Option<Identity>) -> Config {
    Config {
        host: host.into(),
        port,
        called: AE_TITLE.into(),
        calling: "DICOMFS".into(),
        timeout: Duration::from_secs(5),
        max_listing_bytes: 1 << 20,
        keep: Duration::ZERO,
        tls: None,
        identity,
        allow_insecure: false,
    }
}

async fn studies(scp: &Scp, identity: Option<Identity>) -> Result<(), BackendError> {
    let dimse = Dimse::new(config("127.0.0.1", scp.addr.port(), identity)).expect("valid");
    dimse.studies(&StudyQuery::all(10)).await.map(drop)
}

fn password(user: &str, password: &str) -> Identity {
    Identity::Password {
        user: user.into(),
        password: password.into(),
    }
}

fn claim(kind: u8, primary: &str, secondary: &str) -> Claim {
    (kind, primary.into(), secondary.into())
}

#[tokio::test]
async fn each_association_claims_the_configured_identity() {
    let cases = [
        (
            Some(Identity::User("ana".into())),
            Some(claim(1, "ana", "")),
        ),
        (
            Some(password("ana", "s3cret")),
            Some(claim(2, "ana", "s3cret")),
        ),
        (
            Some(Identity::Jwt("h.p.s".into())),
            Some(claim(5, "h.p.s", "")),
        ),
        (None, None),
    ];
    for (n, (identity, want)) in cases.into_iter().enumerate() {
        let scp = Scp::start(Plan {
            identity: want.clone(),
            ..Plan::default()
        })
        .await;
        for _ in 0..2 {
            studies(&scp, identity.clone()).await.expect("studies");
        }
        assert_eq!(scp.claims(), [want.clone(), want], "case {n}");
    }
}

#[tokio::test]
async fn a_server_that_refuses_the_identity_is_unavailable() {
    let scp = Scp::start(Plan {
        identity: Some(claim(2, "ana", "right")),
        ..Plan::default()
    })
    .await;
    for (n, identity) in [Some(password("ana", "wrong")), None]
        .into_iter()
        .enumerate()
    {
        let r = studies(&scp, identity).await;
        assert!(
            matches!(&r, Err(BackendError::Unavailable(m)) if m.contains("rejected")),
            "case {n}: {r:?}"
        );
    }
    assert_eq!(scp.associations().0, 0);
    assert_eq!(scp.claims().len(), 2);
}

#[test]
fn a_passcode_or_token_needs_tls_to_a_remote_host() {
    let jwt = Identity::Jwt("h.p.s".into());
    for (n, identity) in [password("ana", "s3cret"), jwt.clone()]
        .into_iter()
        .enumerate()
    {
        let remote = config("192.0.2.1", 104, Some(identity.clone()));
        assert_eq!(
            Dimse::new(remote.clone()).map(drop),
            Err(ConfigError::Insecure),
            "case {n}"
        );
        let allowed = Config {
            allow_insecure: true,
            ..remote.clone()
        };
        let tls = Config {
            host: "pacs.example".into(),
            tls: Some(Tls::default()),
            ..remote
        };
        let local = config("localhost", 104, Some(identity));
        for (m, c) in [allowed, tls, local].into_iter().enumerate() {
            assert!(Dimse::new(c).is_ok(), "case {n}.{m}");
        }
    }
    let user = config("192.0.2.1", 104, Some(Identity::User("ana".into())));
    assert!(Dimse::new(user).is_ok(), "a user name alone is no secret");
}

#[test]
fn an_empty_or_huge_identity_is_refused() {
    let huge = "x".repeat(40_000);
    let cases = [
        Identity::User(String::new()),
        Identity::Jwt(String::new()),
        password("", "s3cret"),
        password("ana", ""),
        password(&huge, &huge),
        Identity::Jwt(huge.repeat(2)),
    ];
    for (n, identity) in cases.into_iter().enumerate() {
        let r = Dimse::new(config("localhost", 104, Some(identity)));
        assert_eq!(r.map(drop), Err(ConfigError::Identity), "case {n}");
    }
    let big = password(&huge, &"y".repeat(25_000));
    assert!(Dimse::new(config("localhost", 104, Some(big))).is_ok());
}

#[test]
fn debug_output_hides_the_passcode_and_the_token() {
    let p = format!("{:?}", password("ana", "s3cret"));
    let t = format!("{:?}", Identity::Jwt("h.p.s".into()));
    let c = format!(
        "{:?}",
        config("localhost", 104, Some(password("ana", "s3cret")))
    );
    assert!(p.contains("ana") && !p.contains("s3cret"), "{p}");
    assert!(!t.contains("h.p.s"), "{t}");
    assert!(!c.contains("s3cret"), "{c}");
}

/// The server must accept PDUs larger than the request.
#[tokio::test]
async fn an_identity_of_the_largest_size_reaches_the_server() {
    let token = "t".repeat(65_000);
    let scp = Scp::start(Plan {
        max_pdu: 1 << 17,
        ..Plan::default()
    })
    .await;
    studies(&scp, Some(Identity::Jwt(token.clone())))
        .await
        .expect("studies");
    assert_eq!(scp.claims(), [Some(claim(5, &token, ""))]);
}

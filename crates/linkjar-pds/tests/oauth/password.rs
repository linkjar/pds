//! Setting a password from the account page (`docs/SPEC.md` §12.5,
//! §13.5): an account that a provider created gets its second sign-in
//! method, with a code from its mail.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::*;

const NEW_PASSWORD: &str = "three unrelated words";
/// What an account without a password has in the place of a hash.
const NO_PASSWORD: &str = "!external-identity";
const LONG_AGO: &str = "2000-01-01T00:00:00.000Z";
/// The `linkjar` profile with Google as a provider that signs people in.
const LINKJAR: [(&str, &str); 3] = [
    ("PDS_PROFILE", "linkjar"),
    ("PDS_EXTERNAL_GOOGLE_CLIENT_ID", "google-client"),
    ("PDS_EXTERNAL_GOOGLE_CLIENT_SECRET", "google-secret"),
];

fn accounts(server: &Server) -> rusqlite::Connection {
    common::open(&server.dir.root.join("account.sqlite"))
}

fn stored_password(server: &Server) -> String {
    stored_password_of(server, ALICE)
}

fn stored_password_of(server: &Server, did: &str) -> String {
    accounts(server)
        .query_row(
            r#"select "passwordScrypt" from "account" where "did" = ?1"#,
            [did],
            |row| row.get(0),
        )
        .unwrap()
}

fn count(server: &Server, table: &str) -> i64 {
    accounts(server)
        .query_row(
            &format!(r#"select count(*) from "{table}" where "did" = ?1"#),
            [ALICE],
            |row| row.get(0),
        )
        .unwrap()
}

/// The code that the mail carries. The fixture has no mail service, so
/// the test reads the code where the server keeps it.
fn mailed_code(server: &Server) -> Option<String> {
    mailed_code_of(server, ALICE)
}

fn mailed_code_of(server: &Server, did: &str) -> Option<String> {
    use rusqlite::OptionalExtension as _;
    accounts(server)
        .query_row(
            r#"select "token" from "email_token" where "did" = ?1 and "purpose" = 'reset_password'"#,
            [did],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

/// What a test starts from: alice signed in on the device of the test.
struct Signed {
    server: Server,
    /// The access token of her session of an application.
    access: String,
    /// Her legacy session, as `createSession` answered.
    legacy: Value,
    /// The token of the forms.
    csrf: String,
}

/// Signs alice in on the device of the test, with a session of an
/// application and a legacy session. With `passwordless` her account is
/// then as a sign-up with Google leaves it: no password, one linked
/// identity.
async fn prepare(mut server: Server, passwordless: bool) -> Signed {
    server.push(&[]).await;
    let (_, tokens) = server.sign_in(true).await;
    let access = tokens["access_token"].as_str().unwrap().to_owned();
    let legacy = server
        .json_post(
            "com.atproto.server.createSession",
            &json!({"identifier": ALICE, "password": PASSWORD}),
        )
        .await;
    assert_eq!(legacy.status, 200, "{}", legacy.text);
    if passwordless {
        let db = accounts(&server);
        db.execute(
            r#"update "account" set "passwordScrypt" = ?2 where "did" = ?1"#,
            [ALICE, NO_PASSWORD],
        )
        .unwrap();
        db.execute(
            r#"insert into "external_identity" ("provider", "subject", "did", "assertedEmail", "emailVerified", "createdAt", "lastUsedAt") values ('google', 'g-1', ?1, 'alice@gmail.example', 1, ?2, ?2)"#,
            [ALICE, "2026-01-01T00:00:00.000Z"],
        )
        .unwrap();
    }
    let page = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password"),
            None,
            &[],
        )
        .await;
    assert_eq!(page.status, 200, "{}", page.text);
    let csrf = page.field("csrf").unwrap();
    Signed {
        server,
        access,
        legacy: legacy.json(),
        csrf,
    }
}

fn linkjar<'a>(extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    LINKJAR.iter().chain(extra).copied().collect()
}

/// A server whose account alice signed up with Google. Returns the access
/// token of her session of an application and the token of the forms.
async fn signed_in_with_google(extra: &[(&str, &str)]) -> (Server, String, String) {
    let server = Server::start_with(&linkjar(extra)).await;
    let signed = prepare(server, true).await;
    (signed.server, signed.access, signed.csrf)
}

/// What a test runs between the first check of the code and the
/// transaction of the change. The server draws the salt of the hash
/// there, from a source that a test can replace.
type Hook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// [`signed_in_with_google`] on a server that runs a [`Hook`], with an
/// audit log.
async fn hooked() -> (Signed, Hook) {
    let server = Server::start_with(&LINKJAR).await;
    let base = app_state(&server.dir.config).unwrap();
    let hook = Hook::default();
    let (slot, draws) = (Arc::clone(&hook), AtomicU64::new(1));
    let writes = pds_xrpc::WriteState::open(
        base.layout(),
        Arc::clone(base.writes().unwrap().sequencer()),
        pds_types::TidGenerator::new(),
        base.writes().unwrap().settings().clone(),
    )
    .unwrap()
    .with_random(move || {
        let run = slot.lock().unwrap().take();
        if let Some(run) = run {
            run();
        }
        draws.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed)
    });
    let state = pds_xrpc::AppState::new(
        base.config().clone(),
        Arc::clone(base.reads()),
        None,
        base.resolver().clone(),
        base.http().clone(),
        Some(writes),
        linkjar_pds::serve::now_ms,
    );
    state.set_audit(
        pds_xrpc::audit::AuditLog::open(&server.dir.config.layout.audit_db, None).unwrap(),
    );
    // The test talks to this state from here on.
    let listener = common::http::start(pds_xrpc::router(state)).await;
    let server = Server {
        origin: listener.origin.clone(),
        _listener: listener,
        ..server
    };
    (prepare(server, true).await, hook)
}

fn arm(hook: &Hook, run: impl FnOnce() + Send + 'static) {
    *hook.lock().unwrap() = Some(Box::new(run));
}

/// A request with a legacy token.
async fn bearer(server: &Server, method: reqwest::Method, nsid: &str, token: &str) -> (u16, Value) {
    let response = server
        .http
        .request(method, format!("{}/xrpc/{nsid}", server.origin))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    common::http::json_response(response).await
}

/// The audit entries, the oldest first.
fn audit_entries(server: &Server) -> Vec<pds_audit::Draft> {
    let log = pds_xrpc::audit::AuditLog::open(&server.dir.config.layout.audit_db, None).unwrap();
    log.export(1, u64::MAX).unwrap()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let bytes = URL_SAFE_NO_PAD.decode(entry.as_str().unwrap()).unwrap();
            pds_audit::Entry::from_bytes(&bytes).unwrap().what
        })
        .collect()
}

async fn post(server: &mut Server, path: &str, form: &[(&str, &str)]) -> Answer {
    server
        .send(reqwest::Method::POST, path, Some(form), &[])
        .await
}

/// Asks for a code and reads it.
async fn request_code(server: &mut Server, csrf: &str) -> String {
    let sent = post(
        server,
        "/account/password/code",
        &[("csrf", csrf), ("did", ALICE)],
    )
    .await;
    assert_eq!(sent.status, 303, "{}", sent.text);
    mailed_code(server).unwrap()
}

fn set_form<'a>(csrf: &'a str, code: &'a str, password: &'a str) -> [(&'a str, &'a str); 5] {
    [
        ("csrf", csrf),
        ("did", ALICE),
        ("code", code),
        ("password", password),
        ("passwordConfirm", password),
    ]
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one end-to-end protocol scenario
async fn an_account_of_a_provider_sets_a_password_with_the_code_from_its_mail() {
    let (mut server, access, csrf) = signed_in_with_google(&[]).await;
    let key = client_key();
    let manage = format!("/account/{ALICE}/manage");
    let unlink = [
        ("csrf", csrf.as_str()),
        ("did", ALICE),
        ("provider", "google"),
        ("subject", "g-1"),
    ];

    // Without a password, Google is the only way in and cannot go.
    let page = server.send(reqwest::Method::GET, &manage, None, &[]).await;
    assert!(page.text.contains("No password is set."), "{}", page.text);
    assert!(page.text.contains(&format!(
        "<a class=\"lj-row-action\" href=\"/account/{ALICE}/password\">Set a password</a>"
    )));
    assert!(page.text.contains("disabled>Unlink Google</button>"));
    let refused = post(&mut server, "/account/unlink", &unlink).await;
    assert_eq!(refused.status, 400, "{}", refused.text);
    assert!(refused.text.contains("This is your only sign-in method."));
    assert_eq!(count(&server, "external_identity"), 1);

    // The first page mails a code, and leads to the second.
    let first = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password"),
            None,
            &[],
        )
        .await;
    assert!(first.text.contains("Set a password."), "{}", first.text);
    assert!(!first.text.contains("name=\"password\""));
    // Both pages say that Google keeps access, and where it is removed.
    let stays = "<li><strong>Google</strong> · alice@gmail.example</li>";
    assert!(first.text.contains(stays), "{}", first.text);
    assert_eq!(mailed_code(&server), None);
    let mailed = post(
        &mut server,
        "/account/password/code",
        &[("csrf", &csrf), ("did", ALICE)],
    )
    .await;
    let second = format!("/account/{ALICE}/password?view=code");
    assert_eq!(
        (mailed.status, mailed.header("location")),
        (303, Some(second.as_str()))
    );
    let form = server.send(reqwest::Method::GET, &second, None, &[]).await;
    assert_eq!(form.status, 200, "{}", form.text);
    assert!(form.text.contains("name=\"code\"") && form.text.contains("name=\"passwordConfirm\""));
    assert!(form.text.contains(stays), "{}", form.text);
    assert!(
        form.text
            .contains("These sign-in methods stay linked and keep access to your account.")
    );
    assert!(form.text.contains(&format!(
        "<a href=\"/account/{ALICE}/manage#methods\">Sign-in methods</a>"
    )));
    let code = mailed_code(&server).unwrap();

    // Another device that remembers the account.
    accounts(&server)
        .execute(
            r#"insert into "account_device" ("did", "deviceId", "createdAt", "updatedAt") values (?1, 'dev-other', ?2, ?2)"#,
            [ALICE, "2026-01-01T00:00:00.000Z"],
        )
        .unwrap();

    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(
        (set.status, set.header("location")),
        (303, Some(manage.as_str())),
        "{}",
        set.text
    );

    // The password is a hash in the format of every other, and it signs in.
    let stored = stored_password(&server);
    let (salt, hash) = stored.split_once(':').unwrap();
    assert_eq!((salt.len(), hash.len()), (32, 128), "{stored}");
    let session = |password: &'static str| json!({"identifier": ALICE, "password": password});
    let signed_in = server
        .json_post("com.atproto.server.createSession", &session(NEW_PASSWORD))
        .await;
    assert_eq!(signed_in.status, 200, "{}", signed_in.text);
    assert_eq!(signed_in.json()["did"], ALICE);

    // As after a reset: the app password and the session of the
    // application are gone, and so is the other device.
    let app_password = server
        .json_post(
            "com.atproto.server.createSession",
            &session(common::APP_PASSWORD),
        )
        .await;
    assert_eq!(app_password.status, 401, "{}", app_password.text);
    assert_eq!(count(&server, "app_password"), 0);
    let after = server
        .resource(&key, reqwest::Method::GET, GET_SESSION, &access, None)
        .await;
    assert_eq!(after.status, 401, "{}", after.text);
    let devices: Vec<String> = accounts(&server)
        .prepare(r#"select "deviceId" from "account_device" where "did" = ?1"#)
        .unwrap()
        .query_map([ALICE], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(devices.len(), 1, "{devices:?}");
    assert_ne!(devices[0], "dev-other");

    // The notice was written with the change, for the address of the account.
    let notice: (String, String, Option<String>) = accounts(&server)
        .query_row(
            r#"select "action", "recipient", "provider" from "sign_in_notice" where "did" = ?1"#,
            [ALICE],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        notice,
        (
            "password-set".to_owned(),
            "alice@example.com".to_owned(),
            None
        )
    );

    // The audit log has the code and the change, by the page of the device.
    let entries = audit_entries(&server);
    let [.., asked, changed] = entries.as_slice() else {
        panic!("{entries:?}");
    };
    for (entry, action) in [
        (asked, "signin.password.code"),
        (changed, "signin.password"),
    ] {
        assert_eq!(entry.action, action, "{entries:?}");
        assert_eq!(entry.actor, ALICE);
        assert_eq!(entry.subject.as_deref(), Some(ALICE));
        assert_eq!(entry.credential.as_deref(), Some("page"));
        assert_eq!(entry.device_id.as_deref(), Some(devices[0].as_str()));
        assert_eq!(entry.outcome, "ok");
    }

    // The code was good once.
    assert_eq!(mailed_code(&server), None);
    let again = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, "another password"),
    )
    .await;
    assert_eq!(again.status, 400, "{}", again.text);
    assert_eq!(stored_password(&server), stored);

    // This device is still signed in. The password counts as a sign-in
    // method, so the last provider can be unlinked.
    let page = server.send(reqwest::Method::GET, &manage, None, &[]).await;
    assert_eq!(page.status, 200, "{}", page.text);
    assert!(page.text.contains("A password is set."), "{}", page.text);
    assert!(page.text.contains("/password\">Change password</a>"));
    assert!(
        page.text
            .contains("<button type=\"submit\" class=\"lj-row-action\">Unlink Google</button>"),
        "{}",
        page.text
    );
    let unlinked = post(&mut server, "/account/unlink", &unlink).await;
    assert_eq!(
        (unlinked.status, unlinked.header("location")),
        (303, Some(manage.as_str())),
        "{}",
        unlinked.text
    );
    assert_eq!(count(&server, "external_identity"), 0);
}

#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one end-to-end protocol scenario
async fn a_password_is_not_set_without_the_code_or_after_the_session_ended() {
    let (mut server, _, csrf) = signed_in_with_google(&[]).await;
    let code = request_code(&mut server, &csrf).await;

    // The session alone sets nothing: the form needs the code.
    let none = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, "", NEW_PASSWORD),
    )
    .await;
    assert_eq!(none.status, 400, "{}", none.text);
    assert!(
        none.text
            .contains("<div role=\"alert\">Enter the code from the mail.</div>")
    );

    // A code that was not mailed. The page keeps it and no password.
    let wrong = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, "WRONG-C0DE1", NEW_PASSWORD),
    )
    .await;
    assert_eq!(wrong.status, 400, "{}", wrong.text);
    assert!(wrong.text.contains("The code is not the one we sent."));
    assert!(wrong.text.contains("name=\"code\" value=\"WRONG-C0DE1\""));
    assert!(!wrong.text.contains(NEW_PASSWORD));

    // The code of another account.
    let now = pds_types::iso_millis(linkjar_pds::serve::now_ms());
    accounts(&server)
        .execute(
            r#"insert into "email_token" ("purpose", "did", "token", "requestedAt") values ('reset_password', ?1, 'DANAS-CODE2', ?2)"#,
            [common::DANA, now.as_str()],
        )
        .unwrap();
    let foreign = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, "DANAS-CODE2", NEW_PASSWORD),
    )
    .await;
    assert_eq!(foreign.status, 400, "{}", foreign.text);
    assert!(foreign.text.contains("The code is not the one we sent."));

    // A code of another kind: the one that confirms an address.
    accounts(&server)
        .execute(
            r#"insert into "email_token" ("purpose", "did", "token", "requestedAt") values ('confirm_email', ?1, 'OTHER-KIND3', ?2)"#,
            [ALICE, now.as_str()],
        )
        .unwrap();
    let other = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, "OTHER-KIND3", NEW_PASSWORD),
    )
    .await;
    assert_eq!(other.status, 400, "{}", other.text);

    // The right code after its 15 minutes.
    accounts(&server)
        .execute(
            r#"update "email_token" set "requestedAt" = ?1 where "purpose" = 'reset_password'"#,
            [LONG_AGO],
        )
        .unwrap();
    let expired = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(expired.status, 400, "{}", expired.text);
    assert!(expired.text.contains("The code has expired."));

    // An account that is not signed in on this device.
    let stranger = post(
        &mut server,
        "/account/password",
        &[
            ("csrf", &csrf),
            ("did", common::DANA),
            ("code", "DANAS-CODE2"),
            ("password", NEW_PASSWORD),
            ("passwordConfirm", NEW_PASSWORD),
        ],
    )
    .await;
    assert_eq!(
        (stranger.status, stranger.header("location")),
        (303, Some("/account"))
    );

    // A fresh code, and a sign-in on the device that is older than the
    // seven days the account pages accept. The code does not help.
    let code = request_code(&mut server, &csrf).await;
    accounts(&server)
        .execute(
            r#"update "account_device" set "updatedAt" = ?1"#,
            [LONG_AGO],
        )
        .unwrap();
    let stale = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(
        (stale.status, stale.header("location")),
        (303, Some("/account")),
        "{}",
        stale.text
    );
    let page = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password?view=code"),
            None,
            &[],
        )
        .await;
    assert_eq!(
        (page.status, page.header("location")),
        (303, Some("/account"))
    );
    let asked = post(
        &mut server,
        "/account/password/code",
        &[("csrf", &csrf), ("did", ALICE)],
    )
    .await;
    assert_eq!(
        (asked.status, asked.header("location")),
        (303, Some("/account"))
    );
    assert_eq!(mailed_code(&server), Some(code), "no new code was mailed");

    // Nothing changed, and nothing was announced.
    assert_eq!(stored_password(&server), NO_PASSWORD);
    assert_eq!(count(&server, "sign_in_notice"), 0);
    assert_eq!(count(&server, "external_identity"), 1);
    let entries = pds_xrpc::audit::AuditLog::open(&server.dir.config.layout.audit_db, None)
        .unwrap()
        .page(None, 100)
        .unwrap();
    assert!(
        entries
            .iter()
            .all(|entry| entry["action"] != "signin.password"),
        "{entries:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_password_forms_need_the_token_of_the_device_and_this_origin() {
    let (mut server, _, csrf) = signed_in_with_google(&[]).await;
    let code = request_code(&mut server, &csrf).await;
    let good = set_form(&csrf, &code, NEW_PASSWORD);
    let missing: Vec<(&str, &str)> = good[1..].to_vec();
    let mut forged = good;
    forged[0].1 = "0000";

    for form in [missing.as_slice(), forged.as_slice()] {
        for path in ["/account/password", "/account/password/code"] {
            let refused = post(&mut server, path, form).await;
            assert_eq!(refused.status, 403, "{path}: {}", refused.text);
            assert!(
                refused
                    .text
                    .contains("The form does not belong to this session"),
                "{path}: {}",
                refused.text
            );
        }
    }
    // The right token from a page of another site.
    for header in [
        ("origin", "https://elsewhere.example".to_owned()),
        ("sec-fetch-site", "cross-site".to_owned()),
    ] {
        for path in ["/account/password", "/account/password/code"] {
            let refused = server
                .send(
                    reqwest::Method::POST,
                    path,
                    Some(&good),
                    std::slice::from_ref(&header),
                )
                .await;
            assert_eq!(refused.status, 403, "{path}: {}", refused.text);
            assert!(
                refused.text.contains("The form came from another site"),
                "{path}: {}",
                refused.text
            );
        }
    }
    // A device without the session cookie is not the device of the token.
    let cookies = std::mem::take(&mut server.cookies);
    let refused = post(&mut server, "/account/password", &good).await;
    assert_ne!(refused.status, 303, "{}", refused.text);
    server.cookies = cookies;

    assert_eq!(stored_password(&server), NO_PASSWORD);
    assert_eq!(
        mailed_code(&server),
        Some(code.clone()),
        "a refused form mailed a code"
    );
    // The same form with its token is accepted.
    let set = post(&mut server, "/account/password", &good).await;
    assert_eq!(set.status, 303, "{}", set.text);
    assert_ne!(stored_password(&server), NO_PASSWORD);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_weak_password_is_refused_as_on_the_sign_up_page_and_the_code_stays_good() {
    let (mut server, _, csrf) = signed_in_with_google(&[]).await;
    let code = request_code(&mut server, &csrf).await;
    let long = "a".repeat(257);
    for (password, confirmation, message) in [
        (
            "short",
            "short",
            "The password must have at least 8 characters",
        ),
        // Seven characters in fourteen bytes.
        (
            "ééééééé",
            "ééééééé",
            "The password must have at least 8 characters",
        ),
        (long.as_str(), long.as_str(), "The password is too long"),
        (
            NEW_PASSWORD,
            "three unrelated wards",
            "The passwords do not match.",
        ),
        (NEW_PASSWORD, "", "The passwords do not match."),
    ] {
        let form = [
            ("csrf", csrf.as_str()),
            ("did", ALICE),
            ("code", code.as_str()),
            ("password", password),
            ("passwordConfirm", confirmation),
        ];
        let refused = post(&mut server, "/account/password", &form).await;
        assert_eq!(refused.status, 400, "{password}: {}", refused.text);
        assert!(
            refused.text.contains(message),
            "{password}: {}",
            refused.text
        );
        assert!(
            refused
                .text
                .contains(&format!("name=\"code\" value=\"{code}\""))
        );
    }
    assert_eq!(stored_password(&server), NO_PASSWORD);
    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(set.status, 303, "{}", set.text);
}

/// A form of the account page that comes from the address `ip`.
async fn post_from(server: &mut Server, ip: &str, path: &str, form: &[(&str, &str)]) -> Answer {
    let from = [("x-forwarded-for", ip.to_owned())];
    server
        .send(reqwest::Method::POST, path, Some(form), &from)
        .await
}

/// A call of the API that comes from the address `ip`.
async fn api_from(server: &Server, ip: &str, nsid: &str, body: &Value) -> u16 {
    common::http::post(&server.http, &server.origin, nsid, None, Some(body))
        .header("x-forwarded-for", ip)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test(flavor = "multi_thread")]
async fn codes_are_limited_for_an_address_as_a_reset_is_and_for_the_account() {
    let (mut server, _, csrf) = signed_in_with_google(&[("PDS_RATE_LIMITS_ENABLED", "true")]).await;
    let ask = [("csrf", csrf.as_str()), ("did", ALICE)];
    let code_path = "/account/password/code";

    // An address asks for 15 reset mails in an hour, through the API or
    // on the page: both spend the same points.
    let reset = "com.atproto.server.requestPasswordReset";
    let nobody = json!({"email": "nobody@example.com"});
    for n in 0..15 {
        let status = api_from(&server, "203.0.113.1", reset, &nobody).await;
        assert_eq!(status, 200, "request {n}");
    }
    let limited = post_from(&mut server, "203.0.113.1", code_path, &ask).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));
    assert!(limited.header("retry-after").is_some());
    assert_eq!(
        mailed_code(&server),
        None,
        "a limited request mailed a code"
    );

    // An account gets 5 codes in an hour, whatever address asks.
    for n in 0..5 {
        let ip = format!("203.0.113.{}", 10 + n);
        let sent = post_from(&mut server, &ip, code_path, &ask).await;
        assert_eq!(sent.status, 303, "request {n}: {}", sent.text);
    }
    let code = mailed_code(&server).unwrap();
    let limited = post_from(&mut server, "203.0.113.99", code_path, &ask).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));
    assert_eq!(
        mailed_code(&server),
        Some(code),
        "a limited request replaced the code"
    );
    // The limit of the account is not one of the API: a reset is still mailed.
    let alice = json!({"email": "alice@example.com"});
    assert_eq!(api_from(&server, "203.0.113.99", reset, &alice).await, 200);
}

#[tokio::test(flavor = "multi_thread")]
async fn attempts_are_limited_for_an_address_as_a_reset_is_and_for_the_account() {
    let (mut server, _, csrf) = signed_in_with_google(&[("PDS_RATE_LIMITS_ENABLED", "true")]).await;
    let code = request_code(&mut server, &csrf).await;
    let right = set_form(&csrf, &code, NEW_PASSWORD);
    let wrong = set_form(&csrf, "WRONG-C0DE1", NEW_PASSWORD);
    let set_path = "/account/password";

    // An address tries 50 codes in five minutes, through the API or on
    // the page: both spend the same points. Then the right code is
    // refused too.
    let guess = json!({"token": "WRONG-C0DE1", "password": NEW_PASSWORD});
    for n in 0..50 {
        let status = api_from(
            &server,
            "203.0.113.1",
            "com.atproto.server.resetPassword",
            &guess,
        )
        .await;
        assert_eq!(status, 400, "attempt {n}");
    }
    let limited = post_from(&mut server, "203.0.113.1", set_path, &right).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));

    // An account takes 50 attempts in five minutes, whatever address
    // makes them: here two addresses, each under its own limit.
    for n in 0..50 {
        let ip = if n < 25 { "203.0.113.2" } else { "203.0.113.3" };
        let refused = post_from(&mut server, ip, set_path, &wrong).await;
        assert_eq!(refused.status, 400, "attempt {n}: {}", refused.text);
    }
    let limited = post_from(&mut server, "203.0.113.4", set_path, &right).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));
    assert_eq!(stored_password(&server), NO_PASSWORD);
    assert_eq!(mailed_code(&server), Some(code));
}

/// The change does to the legacy sessions what a reset does, and the
/// device that made it gets another session cookie at once.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_ends_the_legacy_sessions_and_a_copy_of_the_cookie_of_the_device() {
    let server = Server::start_with(&LINKJAR).await;
    let Signed {
        mut server,
        legacy,
        csrf,
        ..
    } = prepare(server, true).await;
    let get_session = "com.atproto.server.getSession";
    let refresh_session = "com.atproto.server.refreshSession";
    let old_access = legacy["accessJwt"].as_str().unwrap();
    let old_refresh = legacy["refreshJwt"].as_str().unwrap();
    let get = reqwest::Method::GET;
    assert_eq!(
        bearer(&server, get.clone(), get_session, old_access)
            .await
            .0,
        200
    );
    assert_eq!(count(&server, "refresh_token"), 1);
    assert_eq!(count(&server, "credential_epoch"), 0);

    let code = request_code(&mut server, &csrf).await;
    let copy = server.cookies.clone();
    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(set.status, 303, "{}", set.text);

    // The answer carries another session cookie for the same device.
    let current = server.cookies.clone();
    let part = |cookies: &str, name: &str| {
        cookies
            .split("; ")
            .find_map(|cookie| cookie.strip_prefix(name).map(str::to_owned))
            .unwrap()
    };
    assert_eq!(part(&copy, "dev-id="), part(&current, "dev-id="));
    assert_ne!(part(&copy, "ses-id="), part(&current, "ses-id="));
    // The cookie from before the change is signed out at once: it gets no
    // grace period, as a cookie that rotates by age does.
    let manage = format!("/account/{ALICE}/manage");
    server.cookies.clone_from(&copy);
    let stale = server.send(get.clone(), &manage, None, &[]).await;
    assert_eq!(
        (stale.status, stale.header("location")),
        (303, Some("/account")),
        "{}",
        stale.text
    );
    let ask = [("csrf", csrf.as_str()), ("did", ALICE)];
    server.cookies.clone_from(&copy);
    let stale = post(&mut server, "/account/password/code", &ask).await;
    assert_ne!(stale.status, 303, "{}", stale.text);
    assert_eq!(
        mailed_code(&server),
        None,
        "the copy of the cookie got a code"
    );
    // The cookie of the answer is signed in.
    server.cookies.clone_from(&current);
    let page = server.send(get.clone(), &manage, None, &[]).await;
    assert_eq!(page.status, 200, "{}", page.text);
    assert!(page.text.contains("A password is set."));

    // The account has a credential version now. The legacy session from
    // before it is over: its access token and its refresh token.
    assert_eq!(count(&server, "credential_epoch"), 1);
    assert_eq!(count(&server, "refresh_token"), 0);
    let (status, body) = bearer(&server, get.clone(), get_session, old_access).await;
    assert_eq!(
        (status, &body["error"]),
        (400, &json!("ExpiredToken")),
        "{body}"
    );
    let (status, body) = bearer(&server, reqwest::Method::POST, refresh_session, old_refresh).await;
    assert_ne!(status, 200, "{body}");
    // A session of the new password carries the version and is good.
    let fresh = server
        .json_post(
            "com.atproto.server.createSession",
            &json!({"identifier": ALICE, "password": NEW_PASSWORD}),
        )
        .await;
    assert_eq!(fresh.status, 200, "{}", fresh.text);
    let fresh = fresh.json();
    let access = fresh["accessJwt"].as_str().unwrap();
    assert_eq!(bearer(&server, get, get_session, access).await.0, 200);
    let refresh = fresh["refreshJwt"].as_str().unwrap();
    let (status, body) = bearer(&server, reqwest::Method::POST, refresh_session, refresh).await;
    assert_eq!(status, 200, "{body}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_account_with_a_password_changes_it_with_a_code() {
    let server = Server::start_with(&LINKJAR).await;
    let Signed {
        mut server, csrf, ..
    } = prepare(server, false).await;
    let before = stored_password(&server);

    let first = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password"),
            None,
            &[],
        )
        .await;
    assert!(
        first.text.contains("Change your password."),
        "{}",
        first.text
    );
    // No identity is linked, so the page names none.
    assert!(!first.text.contains("keep access"), "{}", first.text);
    let code = request_code(&mut server, &csrf).await;
    let form = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password?view=code"),
            None,
            &[],
        )
        .await;
    assert!(form.text.contains(">Change password<"), "{}", form.text);
    // The form asks for the code, not for the password before.
    assert!(!form.text.contains("current-password"));

    // The session and the password before are not enough.
    let without = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, "", NEW_PASSWORD),
    )
    .await;
    assert_eq!(without.status, 400, "{}", without.text);
    assert_eq!(stored_password(&server), before);

    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(set.status, 303, "{}", set.text);
    assert_ne!(stored_password(&server), before);
    let session = |password: &'static str| json!({"identifier": ALICE, "password": password});
    let create = "com.atproto.server.createSession";
    let old = server.json_post(create, &session(PASSWORD)).await;
    assert_eq!(old.status, 401, "{}", old.text);
    let new = server.json_post(create, &session(NEW_PASSWORD)).await;
    assert_eq!(new.status, 200, "{}", new.text);
    let action: String = accounts(&server)
        .query_row(
            r#"select "action" from "sign_in_notice" where "did" = ?1"#,
            [ALICE],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(action, "password-set");
}

/// The session can end while the password is hashed. The transaction of
/// the change looks again, at this device and not at any device.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_checks_the_session_of_the_device_again_in_its_transaction() {
    let (
        Signed {
            mut server, csrf, ..
        },
        hook,
    ) = hooked().await;
    let code = request_code(&mut server, &csrf).await;
    // Another device stays signed in to the account.
    let now = pds_types::iso_millis(linkjar_pds::serve::now_ms());
    accounts(&server)
        .execute(
            r#"insert into "account_device" ("did", "deviceId", "createdAt", "updatedAt") values (?1, 'dev-other', ?2, ?2)"#,
            [ALICE, now.as_str()],
        )
        .unwrap();
    // This device signs out after the request passed the first checks.
    let db = accounts(&server);
    arm(&hook, move || {
        let ended = db
            .execute(
                r#"delete from "account_device" where "did" = ?1 and "deviceId" != 'dev-other'"#,
                [ALICE],
            )
            .unwrap();
        assert_eq!(ended, 1);
    });
    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert!(
        hook.lock().unwrap().is_none(),
        "the request did not get to the hash"
    );
    assert_eq!(
        (set.status, set.header("location")),
        (303, Some("/account")),
        "{}",
        set.text
    );
    assert_eq!(stored_password(&server), NO_PASSWORD);
    assert_eq!(count(&server, "sign_in_notice"), 0);
    assert_eq!(
        count(&server, "account_device"),
        1,
        "the other device stays"
    );
    assert_eq!(mailed_code(&server), Some(code), "the code was not used");
    assert!(
        audit_entries(&server)
            .iter()
            .all(|entry| entry.action != "signin.password")
    );
}

/// The code can be replaced, or run out, while the password is hashed.
/// The transaction of the change looks again.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_checks_the_code_again_in_its_transaction() {
    let (
        Signed {
            mut server, csrf, ..
        },
        hook,
    ) = hooked().await;
    for (change, message) in [
        (
            r#"update "email_token" set "token" = 'NEWER-CODE2' where "did" = ?1 and "purpose" = 'reset_password'"#,
            "The code is not the one we sent.",
        ),
        (
            r#"update "email_token" set "requestedAt" = '2000-01-01T00:00:00.000Z' where "did" = ?1 and "purpose" = 'reset_password'"#,
            "The code has expired.",
        ),
    ] {
        let code = request_code(&mut server, &csrf).await;
        let db = accounts(&server);
        arm(&hook, move || {
            assert_eq!(db.execute(change, [ALICE]).unwrap(), 1);
        });
        let set = post(
            &mut server,
            "/account/password",
            &set_form(&csrf, &code, NEW_PASSWORD),
        )
        .await;
        assert!(
            hook.lock().unwrap().is_none(),
            "the request did not get to the hash"
        );
        assert_eq!(set.status, 400, "{}", set.text);
        assert!(set.text.contains(message), "{}", set.text);
        assert_eq!(stored_password(&server), NO_PASSWORD);
        assert_eq!(count(&server, "sign_in_notice"), 0);
    }
}

/// A browser that goes away while the password is hashed ends its
/// request. The change is committed all the same, so its audit entry
/// must be written all the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_whose_browser_went_away_still_gets_its_audit_entry() {
    use std::io::Write as _;

    let (
        Signed {
            mut server, csrf, ..
        },
        hook,
    ) = hooked().await;
    let code = request_code(&mut server, &csrf).await;
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(set_form(&csrf, &code, NEW_PASSWORD))
        .finish();
    let host = server.origin.strip_prefix("http://").unwrap();
    let request = format!(
        "POST /account/password HTTP/1.1\r\nhost: {host}\r\ncookie: {}\r\ncontent-type: application/x-www-form-urlencoded\r\ncontent-length: {}\r\n\r\n{body}",
        server.cookies,
        body.len()
    );
    let mut browser = std::net::TcpStream::connect(host).unwrap();
    browser.write_all(request.as_bytes()).unwrap();
    // The browser closes its connection once the request is at the hash,
    // and the server gets time to notice before the change goes on.
    arm(&hook, move || {
        drop(browser);
        std::thread::sleep(std::time::Duration::from_millis(300));
    });

    let changed = |server: &Server| {
        audit_entries(server)
            .iter()
            .any(|entry| entry.action == "signin.password" && entry.actor == ALICE)
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while stored_password(&server) == NO_PASSWORD || !changed(&server) {
        assert!(
            std::time::Instant::now() < deadline,
            "password set: {}, audit entry: {}",
            stored_password(&server) != NO_PASSWORD,
            changed(&server)
        );
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert!(hook.lock().unwrap().is_none());
    assert_eq!(count(&server, "sign_in_notice"), 1);
}

/// A device does not hold a session of an account that is taken down,
/// so the page and its forms are closed to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_taken_down_account_does_not_get_to_the_page() {
    let (mut server, _, csrf) = signed_in_with_google(&[]).await;
    // The device remembers tara, who is taken down, as it remembers alice.
    let now = pds_types::iso_millis(linkjar_pds::serve::now_ms());
    let remembered = accounts(&server)
        .execute(
            r#"insert into "account_device" ("did", "deviceId", "createdAt", "updatedAt") select ?1, "deviceId", ?2, ?2 from "account_device" where "did" = ?3"#,
            [common::TARA, now.as_str(), ALICE],
        )
        .unwrap();
    assert_eq!(remembered, 1);
    let page = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{}/password", common::TARA),
            None,
            &[],
        )
        .await;
    assert_eq!(
        (page.status, page.header("location")),
        (303, Some("/account")),
        "{}",
        page.text
    );
    let asked = post(
        &mut server,
        "/account/password/code",
        &[("csrf", &csrf), ("did", common::TARA)],
    )
    .await;
    assert_eq!(
        (asked.status, asked.header("location")),
        (303, Some("/account"))
    );
    let codes: i64 = accounts(&server)
        .query_row(r#"select count(*) from "email_token""#, [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(codes, 0);
}

/// The owner decided on 2026-12-05 that a deactivated account sets no
/// password on the page. The other account pages stay open to it.
#[tokio::test(flavor = "multi_thread")]
#[allow(clippy::too_many_lines)] // one end-to-end protocol scenario
async fn a_deactivated_account_sets_no_password_until_it_is_active_again() {
    let dana = common::DANA;
    let (mut server, _, csrf) = signed_in_with_google(&[]).await;
    // The device remembers dana, who is deactivated, as it remembers alice.
    let now = pds_types::iso_millis(linkjar_pds::serve::now_ms());
    let remembered = accounts(&server)
        .execute(
            r#"insert into "account_device" ("did", "deviceId", "createdAt", "updatedAt") select ?1, "deviceId", ?2, ?2 from "account_device" where "did" = ?3"#,
            [dana, now.as_str(), ALICE],
        )
        .unwrap();
    assert_eq!(remembered, 1);
    let before = stored_password_of(&server, dana);
    let get = reqwest::Method::GET;
    let manage = format!("/account/{dana}/manage");
    let page_path = format!("/account/{dana}/password");
    let code_form = format!("{page_path}?view=code");
    let ask = [("csrf", csrf.as_str()), ("did", dana)];

    // Her account page is open, without the way to the password page.
    let page = server.send(get.clone(), &manage, None, &[]).await;
    assert_eq!(page.status, 200, "{}", page.text);
    assert!(page.text.contains("<h2>Sign-in methods</h2>"));
    assert!(!page.text.contains("/password\""), "{}", page.text);

    // The page answers as for an account that is not signed in.
    for path in [&page_path, &code_form] {
        let closed = server.send(get.clone(), path, None, &[]).await;
        assert_eq!(
            (closed.status, closed.header("location")),
            (303, Some("/account")),
            "{path}: {}",
            closed.text
        );
    }
    // No code is mailed.
    let asked = post(&mut server, "/account/password/code", &ask).await;
    assert_eq!(
        (asked.status, asked.header("location")),
        (303, Some("/account")),
        "{}",
        asked.text
    );
    assert_eq!(mailed_code_of(&server, dana), None);

    // A code of a reset, which the API mails to a deactivated account
    // too, sets nothing on the page.
    let reset = server
        .json_post(
            "com.atproto.server.requestPasswordReset",
            &json!({"email": "dana@example.com"}),
        )
        .await;
    assert_eq!(reset.status, 200, "{}", reset.text);
    let code = mailed_code_of(&server, dana).unwrap();
    let form = [
        ("csrf", csrf.as_str()),
        ("did", dana),
        ("code", code.as_str()),
        ("password", NEW_PASSWORD),
        ("passwordConfirm", NEW_PASSWORD),
    ];
    let refused = post(&mut server, "/account/password", &form).await;
    assert_eq!(
        (refused.status, refused.header("location")),
        (303, Some("/account")),
        "{}",
        refused.text
    );
    assert_eq!(stored_password_of(&server, dana), before);
    assert_eq!(mailed_code_of(&server, dana), Some(code.clone()));
    let notices: i64 = accounts(&server)
        .query_row(
            r#"select count(*) from "sign_in_notice" where "did" = ?1"#,
            [dana],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(notices, 0);
    assert!(
        audit_entries(&server)
            .iter()
            .all(|entry| !(entry.actor == dana && entry.action.starts_with("signin.password"))),
    );

    // Active again, the same account uses the page, with the same code.
    let activated = accounts(&server)
        .execute(
            r#"update "actor" set "deactivatedAt" = null, "deleteAfter" = null where "did" = ?1"#,
            [dana],
        )
        .unwrap();
    assert_eq!(activated, 1);
    let page = server.send(get.clone(), &manage, None, &[]).await;
    assert!(
        page.text.contains(&format!(
            "href=\"/account/{dana}/password\">Change password</a>"
        )),
        "{}",
        page.text
    );
    let open = server.send(get, &code_form, None, &[]).await;
    assert_eq!(open.status, 200, "{}", open.text);
    assert!(open.text.contains("name=\"code\""));
    let set = post(&mut server, "/account/password", &form).await;
    assert_eq!(
        (set.status, set.header("location")),
        (303, Some(manage.as_str())),
        "{}",
        set.text
    );
    assert_ne!(stored_password_of(&server, dana), before);
    let signed_in = server
        .json_post(
            "com.atproto.server.createSession",
            &json!({"identifier": dana, "password": NEW_PASSWORD}),
        )
        .await;
    assert_eq!(signed_in.status, 200, "{}", signed_in.text);
    assert_eq!(signed_in.json()["did"], dana);
}

/// An account can be deactivated while the password is hashed. The
/// transaction of the change looks again.
#[tokio::test(flavor = "multi_thread")]
async fn the_change_checks_that_the_account_is_active_again_in_its_transaction() {
    let (
        Signed {
            mut server, csrf, ..
        },
        hook,
    ) = hooked().await;
    let code = request_code(&mut server, &csrf).await;
    let db = accounts(&server);
    arm(&hook, move || {
        let deactivated = db
            .execute(
                r#"update "actor" set "deactivatedAt" = '2026-12-05T00:00:00.000Z' where "did" = ?1"#,
                [ALICE],
            )
            .unwrap();
        assert_eq!(deactivated, 1);
    });
    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert!(
        hook.lock().unwrap().is_none(),
        "the request did not get to the hash"
    );
    assert_eq!(
        (set.status, set.header("location")),
        (303, Some("/account")),
        "{}",
        set.text
    );
    assert_eq!(stored_password(&server), NO_PASSWORD);
    assert_eq!(count(&server, "sign_in_notice"), 0);
    assert_eq!(mailed_code(&server), Some(code), "the code was not used");
}

/// A code that cannot be mailed is not announced as sent.
#[tokio::test(flavor = "multi_thread")]
async fn a_code_that_cannot_be_mailed_is_reported_on_the_page() {
    // Nothing listens on the port of the mail server.
    let (mut server, _, csrf) = signed_in_with_google(&[
        ("PDS_EMAIL_SMTP_URL", "smtp://127.0.0.1:9"),
        ("PDS_EMAIL_FROM_ADDRESS", "pds@example.com"),
    ])
    .await;
    let asked = post(
        &mut server,
        "/account/password/code",
        &[("csrf", &csrf), ("did", ALICE)],
    )
    .await;
    assert_eq!(asked.status, 502, "{}", asked.text);
    assert!(
        asked.text.contains(
            "<div role=\"alert\">The mail with the code could not be sent. Try again later.</div>"
        ),
        "{}",
        asked.text
    );
    // The page stays on its first step, and the log has no mailed code.
    assert!(!asked.text.contains("name=\"code\""));
    assert!(
        audit_entries(&server)
            .iter()
            .all(|entry| entry.action != "signin.password.code")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_stock_profile_has_no_page_that_sets_a_password() {
    let mut server = Server::start().await;
    server.push(&[]).await;
    server.sign_in(true).await;
    let manage = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/manage"),
            None,
            &[],
        )
        .await;
    assert_eq!(manage.status, 200, "{}", manage.text);
    assert!(manage.text.contains("A password is set."));
    assert!(!manage.text.contains("/password"), "{}", manage.text);
    let csrf = manage.field("csrf").unwrap();
    let before = stored_password(&server);

    let page = server
        .send(
            reqwest::Method::GET,
            &format!("/account/{ALICE}/password"),
            None,
            &[],
        )
        .await;
    assert_eq!(page.status, 404, "{}", page.text);
    let asked = post(
        &mut server,
        "/account/password/code",
        &[("csrf", &csrf), ("did", ALICE)],
    )
    .await;
    assert_eq!(asked.status, 404, "{}", asked.text);
    assert_eq!(mailed_code(&server), None);

    // Not with a code of the reset either.
    let requested = server
        .json_post(
            "com.atproto.server.requestPasswordReset",
            &json!({"email": "alice@example.com"}),
        )
        .await;
    assert_eq!(requested.status, 200, "{}", requested.text);
    let code = mailed_code(&server).unwrap();
    let set = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(set.status, 404, "{}", set.text);
    assert_eq!(stored_password(&server), before);
}

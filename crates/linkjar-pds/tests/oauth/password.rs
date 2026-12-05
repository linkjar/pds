//! Setting a password from the account page (`docs/SPEC.md` §12.5,
//! §13.5): an account that a provider created gets its second sign-in
//! method, with a code from its mail.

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
    accounts(server)
        .query_row(
            r#"select "passwordScrypt" from "account" where "did" = ?1"#,
            [ALICE],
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
    use rusqlite::OptionalExtension as _;
    accounts(server)
        .query_row(
            r#"select "token" from "email_token" where "did" = ?1 and "purpose" = 'reset_password'"#,
            [ALICE],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

/// A server whose account alice is as a sign-up with Google leaves it:
/// no password, one linked identity. She is signed in on the device of
/// the test and has a session of an application. Returns the access
/// token of that session and the token of the forms.
async fn signed_in_with_google(extra: &[(&str, &str)]) -> (Server, String, String) {
    let vars: Vec<(&str, &str)> = LINKJAR.iter().chain(extra).copied().collect();
    let mut server = Server::start_with(&vars).await;
    server.push(&[]).await;
    let (_, tokens) = server.sign_in(true).await;
    let access = tokens["access_token"].as_str().unwrap().to_owned();
    let db = accounts(&server);
    db.execute(
        r#"update "account" set "passwordScrypt" = ?2 where "did" = ?1"#,
        [ALICE, NO_PASSWORD],
    )
    .unwrap();
    db.execute(
        r#"insert into "external_identity" ("provider", "subject", "did", "assertedEmail", "emailVerified", "createdAt", "lastUsedAt") values ('google', 'g-1', ?1, 'alice@example.com', 1, ?2, ?2)"#,
        [ALICE, "2026-01-01T00:00:00.000Z"],
    )
    .unwrap();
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
    (server, access, csrf)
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
    let log = pds_xrpc::audit::AuditLog::open(&server.dir.config.layout.audit_db, None).unwrap();
    let bundle = log.export(1, u64::MAX).unwrap();
    let entries: Vec<pds_audit::Draft> = bundle["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            let bytes = URL_SAFE_NO_PAD.decode(entry.as_str().unwrap()).unwrap();
            pds_audit::Entry::from_bytes(&bytes).unwrap().what
        })
        .collect();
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

#[tokio::test(flavor = "multi_thread")]
async fn codes_and_attempts_are_limited_as_a_password_reset_is() {
    let (mut server, _, csrf) = signed_in_with_google(&[("PDS_RATE_LIMITS_ENABLED", "true")]).await;
    let ask = [("csrf", csrf.as_str()), ("did", ALICE)];

    // An address asks for 15 codes in an hour.
    for n in 0..15 {
        let sent = post(&mut server, "/account/password/code", &ask).await;
        assert_eq!(sent.status, 303, "request {n}: {}", sent.text);
    }
    let code = mailed_code(&server).unwrap();
    let limited = post(&mut server, "/account/password/code", &ask).await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));
    assert!(limited.header("retry-after").is_some());
    assert_eq!(
        mailed_code(&server),
        Some(code.clone()),
        "a limited request mailed a code"
    );
    // The reset of the API spends the same points.
    let reset = server
        .json_post(
            "com.atproto.server.requestPasswordReset",
            &json!({"email": "alice@example.com"}),
        )
        .await;
    assert_eq!(reset.status, 429, "{}", reset.text);

    // An address tries 50 codes in five minutes. Then the right one is
    // refused too.
    for n in 0..50 {
        let wrong = post(
            &mut server,
            "/account/password",
            &set_form(&csrf, "WRONG-C0DE1", NEW_PASSWORD),
        )
        .await;
        assert_eq!(wrong.status, 400, "attempt {n}: {}", wrong.text);
    }
    let limited = post(
        &mut server,
        "/account/password",
        &set_form(&csrf, &code, NEW_PASSWORD),
    )
    .await;
    assert_eq!(limited.status, 429, "{}", limited.text);
    assert!(limited.text.contains("Too many attempts. Try again later."));
    assert_eq!(stored_password(&server), NO_PASSWORD);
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

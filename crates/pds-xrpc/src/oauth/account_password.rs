//! Setting the password of an account from its account page
//! (`docs/SPEC.md` §12.5, §13.5).
//!
//! An account that an identity provider created has no password. Its
//! owner sets one here, and the account then has a second sign-in method,
//! so the identity can be unlinked. An account with a password changes it
//! the same way.
//!
//! The session of the account page is not enough. The server mails a code
//! to the address of the account, as a password reset does, and the form
//! that sets the password carries it. The code is the one of the reset:
//! one for an account at a time, good for 15 minutes and for one use.
//!
//! The change ends what a reset ends, with two exceptions: the device
//! that made it stays signed in, and the linked identities stay. The
//! device gets another session identifier, so a copy of its cookie is
//! signed out. The pages name the identities that stay.
//!
//! The pages are for an active account. A deactivated account that a
//! device remembers has the other account pages, and not these.

use axum::http::StatusCode;
use axum::response::Response;
use pds_oauth::pages::{self, SetPassword, Shell};
use pds_oauth::token::{AUTHENTICATION_MAX_AGE_MS, Id};
use pds_storage::Availability;

use super::account::{CSRF_PURPOSE, method_lines, to};
use super::authorize::{Device, csrf, device_cookies, html, new_nonce};
use super::{Fields, OAuthError, account_snapshot, millis};
use crate::api::email::{create_token, valid_token, valid_token_in};
use crate::error::XrpcError;
use crate::mail::Template;
use crate::ratelimit::{Key, Limit, consume, of_route};
use crate::state::AppState;

/// The email token that the code is: the one of a password reset. A code
/// that the reset mail of the app carries is good here too, and the
/// other way round.
const PURPOSE: &str = "reset_password";

/// The form that sends a code.
pub(super) const CODE_PATH: &str = "/account/password/code";
/// The form that sets the password.
pub(super) const SET_PATH: &str = "/account/password";

const TOO_MANY: &str = "Too many attempts. Try again later.";

/// The codes of one account, whatever address asks: 15 a day and 5 an
/// hour, as the mails an account asks for through the API.
const CODES_OF_AN_ACCOUNT: [Limit; 2] = [
    of_route("account.password.code-0", 86_400, 15),
    of_route("account.password.code-1", 3600, 5),
];
/// The attempts on one account, whatever address makes them: 50 in five
/// minutes, as an address has for `resetPassword`.
const ATTEMPTS_ON_AN_ACCOUNT: Limit = of_route("account.password-0", 300, 50);

/// Whether the profile has the pages (SPEC §12.5). Without them the
/// paths are not routes of the server.
pub(super) fn offered(state: &AppState) -> bool {
    state.config().profile.sets_passwords()
}

/// Whether the pages are open to the account: the profile has them, and
/// the account is active. A deactivated account sets no password here
/// (SPEC §13.6); a device holds no session of one that is taken down.
pub(super) async fn open_to(state: &AppState, did: &str) -> Result<bool, OAuthError> {
    if !offered(state) {
        return Ok(false);
    }
    let did = did.to_owned();
    account_snapshot(state, move |db| {
        Ok(db.actor(&did, Availability::ACTIVE)?.is_some())
    })
    .await
}

/// The account of the path of the page, `/account/<did>/password`.
pub(super) fn account_of(path: &str) -> Option<&str> {
    path.strip_prefix("/account/")?.strip_suffix("/password")
}

/// One account on the device that asks.
#[derive(Clone, Copy)]
pub(super) struct Owner<'a> {
    pub(super) device: &'a Device,
    pub(super) did: &'a str,
    pub(super) handle: &'a str,
}

/// Which of the two pages.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The button that sends a code.
    Code,
    /// The code and the password.
    Set,
}

async fn render(
    state: &AppState,
    owner: Owner<'_>,
    step: Step,
    status: StatusCode,
    code: &str,
    error: Option<&str>,
) -> Result<Response, OAuthError> {
    let did = owner.did.to_owned();
    let (has_password, identities) = account_snapshot(state, move |db| {
        Ok((db.has_password(&did)?, db.external_identities(&did)?))
    })
    .await?;
    // Every identity is named, also one of a provider without
    // credentials: it signs in again once the provider has them.
    let linked = method_lines(&state.config().profile.providers(), &identities);
    let nonce = new_nonce();
    let token = csrf(state, &owner.device.id, CSRF_PURPOSE);
    let shell = Shell {
        nonce: &nonce,
        brand: state.config().brand(),
    };
    let page = SetPassword {
        csrf: &token,
        did: owner.did,
        handle: owner.handle,
        has_password,
        linked: &linked,
        code,
        error,
    };
    let body = match step {
        Step::Code => pages::password_code(shell, &page),
        Step::Set => pages::password_set(shell, &page),
    };
    Ok(html(status, &nonce, &owner.device.cookies, body))
}

/// `GET /account/<did>/password`. `view=code` is the second page. An
/// account that is not active gets the answer of one that is not signed
/// in on the device.
pub(super) async fn page(
    state: &AppState,
    owner: Owner<'_>,
    query: Option<&str>,
) -> Result<Response, OAuthError> {
    if !open_to(state, owner.did).await? {
        return Ok(super::account::back(&owner.device.cookies));
    }
    let has_code = url::form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .any(|(name, value)| name == "view" && value == "code");
    let step = if has_code { Step::Set } else { Step::Code };
    render(state, owner, step, StatusCode::OK, "", None).await
}

/// `POST /account/password/code`: mails a code to the address of the
/// account. An address has the limits of `requestPasswordReset`, in the
/// same buckets, and the account has its own.
async fn send_code(state: &AppState, owner: Owner<'_>) -> Result<Response, OAuthError> {
    let limits = [
        (
            of_route("com.atproto.server.requestPasswordReset-0", 86_400, 50),
            Key::Ip,
            1,
        ),
        (
            of_route("com.atproto.server.requestPasswordReset-1", 3600, 15),
            Key::Ip,
            1,
        ),
        (CODES_OF_AN_ACCOUNT[0], Key::Text(owner.did), 1),
        (CODES_OF_AN_ACCOUNT[1], Key::Text(owner.did), 1),
    ];
    if consume(state, &limits).is_err() {
        let status = StatusCode::TOO_MANY_REQUESTS;
        return render(state, owner, Step::Code, status, "", Some(TOO_MANY)).await;
    }
    let did = owner.did.to_owned();
    let email = account_snapshot(state, move |db| {
        Ok(db
            .account(&did, false, Availability::ANY)?
            .and_then(|account| account.email))
    })
    .await?;
    let Some(email) = email else {
        let message = "This account has no email address to send a code to.";
        return render(
            state,
            owner,
            Step::Code,
            StatusCode::BAD_REQUEST,
            "",
            Some(message),
        )
        .await;
    };
    let token = create_token(state, owner.did, PURPOSE)
        .await
        .map_err(|error| OAuthError::server(error.message))?;
    let sent = state
        .config()
        .mail
        .send(Template::ResetPassword, &email, &token, Some(owner.handle))
        .await;
    if let Err(error) = sent {
        // The cause may name an address, so the page does not show it.
        tracing::warn!(error = %error.message, "a password code was not delivered");
        let message = "The mail with the code could not be sent. Try again later.";
        return render(
            state,
            owner,
            Step::Code,
            StatusCode::BAD_GATEWAY,
            "",
            Some(message),
        )
        .await;
    }
    crate::audit::record_page(
        state,
        "signin.password.code",
        owner.did,
        &owner.device.id,
        None,
        None,
    )
    .await;
    Ok(to(
        &format!("/account/{}/password?view=code", owner.did),
        &owner.device.cookies,
    ))
}

/// What the transaction of the change did.
enum Outcome {
    Set,
    /// The device is no longer signed in to the account, or the account
    /// is no longer active.
    Closed,
}

/// What the form of the change carries, and the session identifier the
/// device gets with it.
struct Change {
    did: String,
    device_id: String,
    code: String,
    password: String,
    session: String,
}

/// Sets the password and writes the audit entry of it.
///
/// The caller runs this as a task of its own. A browser that goes away
/// ends the request, but not the task: the blocking worker would commit
/// the change anyway, and the entry must follow it.
async fn change(state: AppState, change: Change) -> Result<Outcome, XrpcError> {
    let (did, device_id) = (change.did.clone(), change.device_id.clone());
    let outcome = state
        .blocking(move |state| {
            let Change {
                did,
                device_id,
                code,
                password,
                session,
            } = change;
            let writes = crate::api::writes(state)?;
            // A code that is wrong costs no hash.
            valid_token(state, PURPOSE, &code, Some(&did))?;
            let mut salt = [0_u8; 16];
            for chunk in salt.chunks_mut(8) {
                chunk.copy_from_slice(&writes.random().to_be_bytes());
            }
            let hash =
                crate::password::hash_with_salt(&password, &data_encoding::HEXLOWER.encode(&salt))
                    .ok_or_else(|| XrpcError::internal("the password could not be hashed"))?;
            let epoch = crate::auth::credential_fingerprint(&state.config().auth, &hash)
                .ok_or_else(|| {
                    XrpcError::internal("the credential version could not be computed")
                })?;
            let notice = state
                .config()
                .profile
                .produces_notices()
                .then(|| super::new_id(Id::Request));
            let now_ms = state.now_ms();
            writes.with_accounts(|db| {
                db.with_account_lock(&did, |db| {
                    // The session may have ended, the account may have
                    // been deactivated, and the code may have been used,
                    // while the password was hashed.
                    let signed_in = db.device_accounts(&device_id)?.iter().any(|remembered| {
                        remembered.did == did
                            && now_ms - millis(&remembered.updated_at) <= AUTHENTICATION_MAX_AGE_MS
                    });
                    if !signed_in || db.actor(&did, Availability::ACTIVE)?.is_none() {
                        return Ok(Outcome::Closed);
                    }
                    valid_token_in(db, now_ms, PURPOSE, &code, Some(&did))?;
                    db.set_password(
                        &did,
                        &hash,
                        &epoch,
                        (&device_id, &session),
                        notice.as_deref().map(|id| (id, now_ms)),
                    )?;
                    Ok::<_, XrpcError>(Outcome::Set)
                })
            })
        })
        .await?;
    if matches!(outcome, Outcome::Set) {
        crate::audit::record_page(&state, "signin.password", &did, &device_id, None, None).await;
    }
    Ok(outcome)
}

/// `POST /account/password`: sets the password when the code is the one
/// that was mailed. An address has the limit of `resetPassword`, in the
/// same bucket, and the account has its own.
async fn set(state: &AppState, owner: Owner<'_>, fields: &Fields) -> Result<Response, OAuthError> {
    let field = |name: &str| fields.get(name).map_or("", String::as_str);
    let code = field("code").trim().to_owned();
    let password = field("password").to_owned();
    let limits = [
        (
            of_route("com.atproto.server.resetPassword-0", 300, 50),
            Key::Ip,
            1,
        ),
        (ATTEMPTS_ON_AN_ACCOUNT, Key::Text(owner.did), 1),
    ];
    let refusal = if consume(state, &limits).is_err() {
        Some((StatusCode::TOO_MANY_REQUESTS, TOO_MANY))
    } else if code.is_empty() {
        Some((StatusCode::BAD_REQUEST, "Enter the code from the mail."))
    } else {
        crate::password::check_new(&password, field("passwordConfirm"))
            .err()
            .map(|message| (StatusCode::BAD_REQUEST, message))
    };
    if let Some((status, message)) = refusal {
        return render(state, owner, Step::Set, status, &code, Some(message)).await;
    }
    // The device gets another session identifier with the change. The
    // identifier before it is good for no further request.
    let session = super::new_id(Id::Session);
    let job = tokio::spawn(change(
        state.clone(),
        Change {
            did: owner.did.to_owned(),
            device_id: owner.device.id.clone(),
            code: code.clone(),
            password,
            session: session.clone(),
        },
    ));
    let outcome = job
        .await
        .map_err(|_| OAuthError::server("the password change did not finish"))?;
    let message = match outcome {
        Ok(Outcome::Set) => {
            return Ok(to(
                &format!("/account/{}/manage", owner.did),
                &device_cookies(state, &owner.device.id, &session),
            ));
        }
        Ok(Outcome::Closed) => return Ok(super::account::back(&owner.device.cookies)),
        Err(error) if error.error == "InvalidToken" => {
            "The code is not the one we sent. Check it, or send a new code."
        }
        Err(error) if error.error == "ExpiredToken" => "The code has expired. Send a new code.",
        Err(error) => return Err(OAuthError::server(error.message)),
    };
    render(
        state,
        owner,
        Step::Set,
        StatusCode::BAD_REQUEST,
        &code,
        Some(message),
    )
    .await
}

/// `POST /account/password/code` and `POST /account/password`, for an
/// account that is signed in on the device and a form that carries the
/// token of the device. An account that is not active gets the answer of
/// one that is not signed in: no code is mailed and nothing changes.
pub(super) async fn post(
    state: &AppState,
    owner: Owner<'_>,
    path: &str,
    fields: &Fields,
) -> Result<Response, OAuthError> {
    if !open_to(state, owner.did).await? {
        return Ok(super::account::back(&owner.device.cookies));
    }
    if path == CODE_PATH {
        send_code(state, owner).await
    } else {
        set(state, owner, fields).await
    }
}

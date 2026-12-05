//! The dispatcher of sign-in notices (`docs/SPEC.md` §12.6; patch 100).
//!
//! A change of a sign-in method writes a notice in the transaction of the
//! change. This dispatcher sends the notices that are due. A notice that
//! is not delivered stays, and waits longer after each failure: from one
//! minute to one hour. Delivery is at least once.

use std::time::Duration;

use super::{accounts, iso, issuer};
use crate::state::AppState;

/// How many notices one pass sends.
const BATCH: u32 = 100;
/// How often the dispatcher looks for notices.
pub const INTERVAL: Duration = Duration::from_secs(60);
const FIRST_RETRY_MS: i64 = 60 * 1000;
const LAST_RETRY_MS: i64 = 60 * 60 * 1000;

/// How long a notice waits after its `failures`th failed delivery.
fn retry_delay_ms(failures: i64) -> i64 {
    let doublings = u32::try_from(failures.clamp(0, 16)).unwrap_or(16);
    FIRST_RETRY_MS
        .saturating_mul(1_i64 << doublings)
        .min(LAST_RETRY_MS)
}

/// What the mail of a notice says changed. `method` is the provider of a
/// link or an unlink. `linked` are the identities that the account has
/// after a change of its password: a new password leaves them, so the
/// mail names each one and says where it is removed.
fn change_text(action: &str, method: &str, linked: &[String], account_page: &str) -> String {
    match action {
        "password-set" if linked.is_empty() => {
            "Your account password was set or changed.".to_owned()
        }
        "password-set" => format!(
            "Your account password was set or changed. These sign-in methods are still linked \
             to your account and keep access to it: {}. A new password does not remove them. If \
             you do not recognise one, remove it under Sign-in methods on your account page: \
             {account_page}",
            linked.join(", ")
        ),
        "linked" => format!("{method} was linked to your account."),
        _ => format!("{method} was unlinked from your account."),
    }
}

/// Sends the notices that are due. Returns how many were delivered.
pub async fn dispatch_once(state: &AppState) -> usize {
    let now_ms = state.now_ms();
    let Ok(due) = accounts(state, move |db| db.due_notices(now_ms, BATCH)).await else {
        return 0;
    };
    let providers = state.config().profile.providers();
    let mut delivered = 0;
    for notice in due {
        let method = notice
            .provider
            .as_deref()
            .and_then(|id| providers.iter().find(|provider| provider.id == id))
            .map_or("A sign-in method", |provider| provider.label);
        // The identities that the account has when the mail goes out. A
        // password reset removed them, so its mail names none.
        let linked: Vec<String> = if notice.action == "password-set" {
            let did = notice.did.clone();
            let Ok(identities) = accounts(state, move |db| db.external_identities(&did)).await
            else {
                // The notice stays and is tried on the next pass.
                continue;
            };
            super::account::method_lines(&providers, &identities)
                .into_iter()
                .map(|line| match line.email {
                    Some(email) => format!("{} ({email})", line.label),
                    None => line.label,
                })
                .collect()
        } else {
            Vec::new()
        };
        let account_page = format!("{}/account", issuer(state));
        let change = change_text(&notice.action, method, &linked, &account_page);
        let sent = state
            .config()
            .mail
            .send_notice(
                &notice.id,
                &notice.recipient,
                &change,
                &notice.did,
                &iso(notice.created_ms),
            )
            .await;
        let id = notice.id.clone();
        let stored = if sent.is_ok() {
            delivered += 1;
            accounts(state, move |db| db.delete_notice(&id)).await
        } else {
            // The cause may name an address, so it stays out of the log.
            let next = now_ms + retry_delay_ms(notice.attempts);
            accounts(state, move |db| db.retry_notice(&id, next)).await
        };
        if stored.is_err() {
            tracing::warn!("a sign-in notice could not be updated");
        }
    }
    delivered
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_notice_waits_from_one_minute_to_one_hour() {
        assert_eq!(retry_delay_ms(0), 60_000);
        assert_eq!(retry_delay_ms(1), 120_000);
        assert_eq!(retry_delay_ms(5), 1_920_000);
        assert_eq!(retry_delay_ms(6), 3_600_000);
        assert_eq!(retry_delay_ms(1000), 3_600_000);
        assert_eq!(retry_delay_ms(-1), 60_000);
    }

    /// A password that the owner set on the account page leaves the
    /// linked identities. The mail names them, and where one is removed.
    #[test]
    fn the_notice_of_a_password_names_the_identities_that_keep_access() {
        let page = "https://pds.test/account";
        let linked = ["Google (alice@example.com)".to_owned(), "GitHub".to_owned()];
        assert_eq!(
            change_text("password-set", "A sign-in method", &linked, page),
            "Your account password was set or changed. These sign-in methods are still linked \
             to your account and keep access to it: Google (alice@example.com), GitHub. A new \
             password does not remove them. If you do not recognise one, remove it under \
             Sign-in methods on your account page: https://pds.test/account"
        );
        // After a reset the account has none.
        assert_eq!(
            change_text("password-set", "A sign-in method", &[], page),
            "Your account password was set or changed."
        );
        assert_eq!(
            change_text("linked", "Google", &linked, page),
            "Google was linked to your account."
        );
        assert_eq!(
            change_text("unlinked", "Google", &linked, page),
            "Google was unlinked from your account."
        );

        // The text reaches the mail and its plain alternative, escaped.
        let config = crate::mail::MailConfig {
            templates: crate::mail::Templates::of(&pds_ext_linkjar::Linkjar::default()),
            ..crate::mail::MailConfig::default()
        };
        let evil = ["<b>Google</b> (a@example.com)".to_owned()];
        let change = change_text("password-set", "", &evil, page);
        let html = config
            .render_with(
                crate::mail::Template::SignInMethodChange,
                "",
                None,
                &[("change", &change), ("did", "did:plc:abc"), ("time", "t")],
            )
            .unwrap();
        assert!(html.contains("keep access to it: &lt;b&gt;Google&lt;/b&gt; (a@example.com)."));
        assert!(html.contains("on your account page: https://pds.test/account"));
    }
}

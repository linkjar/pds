//! The pages that set the password of an account from its account page
//! (`docs/SPEC.md` §12.5, §13.5).
//!
//! There are two. The first sends a code to the address of the account.
//! The second takes the code and the password. Both are one centred
//! column, as the sign-in page of the account pages.

use super::{
    Kind, SIGN_UP_PASSWORD, Shell, alert, button, document, escape, field, heading, stage,
};

/// What both pages carry.
#[derive(Debug, Clone, Copy)]
pub struct SetPassword<'a> {
    /// The token that ties a form to the device.
    pub csrf: &'a str,
    /// The account.
    pub did: &'a str,
    /// Its handle.
    pub handle: &'a str,
    /// Whether the account has a password, which the new one replaces.
    pub has_password: bool,
    /// The code the person typed, after a refusal.
    pub code: &'a str,
    /// What the last action had to say.
    pub error: Option<&'a str>,
}

/// The two password fields and their tools. The ids are the ones that
/// [`SIGN_UP_PASSWORD`] reads: the page of the sign-up has the same.
const PASSWORD_FIELDS: &str = r#"<div class="lj-field">
<label for="password">New password</label>
<input id="password" type="password" name="password" autocomplete="new-password" minlength="8" autocapitalize="none" spellcheck="false" aria-describedby="password-length password-advice password-caps" required>
<p id="password-length" class="lj-hint">Use at least 8 characters.</p>
<p id="password-advice" class="lj-hint">A few unrelated words work well. You can also use your password manager.</p>
</div>
<div class="lj-field">
<label for="passwordConfirm">Confirm password</label>
<input id="passwordConfirm" type="password" name="passwordConfirm" autocomplete="new-password" autocapitalize="none" spellcheck="false" aria-describedby="password-match password-caps" required>
<p id="password-match" class="lj-hint lj-password-status" aria-live="polite" aria-atomic="true">Enter the same password again to catch typos.</p>
</div>
<div class="lj-password-tools">
<button id="password-reveal" class="lj-quiet" type="button" aria-controls="password passwordConfirm" aria-pressed="false" hidden>Show passwords</button>
<p id="password-caps" class="lj-hint" role="status" hidden>Caps Lock is on.</p>
</div>"#;

impl SetPassword<'_> {
    const fn title(&self) -> &'static str {
        if self.has_password {
            "Change your password."
        } else {
            "Set a password."
        }
    }

    const fn tab(&self) -> &'static str {
        if self.has_password {
            "Change your password"
        } else {
            "Set a password"
        }
    }

    /// The hidden fields of a form: the token and the account.
    fn hidden(&self) -> String {
        format!(
            "<input type=\"hidden\" name=\"csrf\" value=\"{}\"><input type=\"hidden\" name=\"did\" value=\"{}\">",
            escape(self.csrf),
            escape(self.did)
        )
    }

    /// The form of one button that sends a code.
    fn send_code(&self, kind: Kind, label: &str) -> String {
        format!(
            "<form method=\"post\" action=\"/account/password/code\">{}<div class=\"lj-actions\">{}</div></form>",
            self.hidden(),
            button(kind, "", label)
        )
    }

    fn back(&self) -> String {
        format!(
            "<a class=\"lj-quiet\" href=\"/account/{}/manage\">Back to your account</a>",
            escape(self.did)
        )
    }
}

/// The first page: the button that sends a code to the address of the
/// account.
pub fn password_code(shell: Shell<'_>, page: &SetPassword<'_>) -> String {
    let lede = format!("For your account <strong>{}</strong>.", escape(page.handle));
    let panel = format!(
        "{}{}<p class=\"lj-note\">To confirm it is you, we send a code to the email address of this account. The code works for 15 minutes.</p>{}\
<div class=\"lj-actions\"><a class=\"lj-quiet\" href=\"/account/{}/password?view=code\">I have a code</a>{}</div>",
        heading(page.title(), Some(&lede)),
        alert(page.error),
        page.send_code(Kind::Primary, "Email me a code"),
        escape(page.did),
        page.back(),
    );
    document(shell, page.tab(), &stage(&panel), None)
}

/// The second page: the code from the mail and the password, twice.
pub fn password_set(shell: Shell<'_>, page: &SetPassword<'_>) -> String {
    let code = format!(
        "<input id=\"code\" type=\"text\" name=\"code\" value=\"{}\" autocomplete=\"one-time-code\" autocapitalize=\"characters\" spellcheck=\"false\" required autofocus>",
        escape(page.code)
    );
    let panel = format!(
        "{}{}<form method=\"post\" action=\"/account/password\">{}{}{PASSWORD_FIELDS}\
<p class=\"lj-note\">This signs you out of your apps and of your other devices, and removes your app passwords. This device stays signed in.</p>\
<div class=\"lj-actions\">{}</div></form>{}<div class=\"lj-actions\">{}</div>",
        heading(
            page.title(),
            Some("Enter the code from the mail we sent you, and choose your password.")
        ),
        alert(page.error),
        page.hidden(),
        field(
            "code",
            "Code from the mail",
            &code,
            Some("Ten characters, such as <strong>ABCDE-FGHIJ</strong>.")
        ),
        button(
            Kind::Primary,
            "",
            if page.has_password {
                "Change password"
            } else {
                "Set password"
            }
        ),
        page.send_code(Kind::Quiet, "Send a new code"),
        page.back(),
    );
    document(shell, page.tab(), &stage(&panel), Some(SIGN_UP_PASSWORD))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pages::Brand;

    const SHELL: Shell<'static> = Shell {
        nonce: "n",
        brand: Brand {
            name: "pds.test",
            logo: None,
            home: None,
            terms: None,
            privacy: None,
            support: None,
        },
    };

    const PAGE: SetPassword<'static> = SetPassword {
        csrf: "csrf",
        did: "did:plc:abc",
        handle: "<a>.test",
        has_password: false,
        code: "",
        error: None,
    };

    #[test]
    fn the_first_page_sends_a_code_and_the_second_takes_it_with_the_password() {
        let first = password_code(SHELL, &PAGE);
        assert!(first.contains("<h1 class=\"lj-title\">Set a password.</h1>"));
        assert!(first.contains("<strong>&lt;a&gt;.test</strong>"));
        assert!(first.contains(
            "<form method=\"post\" action=\"/account/password/code\"><input type=\"hidden\" name=\"csrf\" value=\"csrf\"><input type=\"hidden\" name=\"did\" value=\"did:plc:abc\">"
        ));
        assert!(first.contains(">Email me a code<span class=\"lj-chip\""));
        assert!(first.contains("href=\"/account/did:plc:abc/password?view=code\""));
        assert!(!first.contains("name=\"password\"") && !first.contains("<script"));

        let second = password_set(
            SHELL,
            &SetPassword {
                code: "AB\"DE-FGHIJ",
                error: Some("Token is invalid"),
                ..PAGE
            },
        );
        assert!(second.contains("<form method=\"post\" action=\"/account/password\">"));
        assert!(second.contains("name=\"code\" value=\"AB&quot;DE-FGHIJ\""));
        assert!(second.contains("<div role=\"alert\">Token is invalid</div>"));
        assert!(second.contains(">Set password<span class=\"lj-chip\""));
        assert!(second.contains(">Send a new code</button>"));
        assert!(second.contains("removes your app passwords"));
        // A password is never written back into a page.
        assert!(!second.contains("name=\"password\" value"));
        assert!(!second.contains("name=\"passwordConfirm\" value"));

        let change = SetPassword {
            has_password: true,
            ..PAGE
        };
        assert!(password_code(SHELL, &change).contains("Change your password."));
        assert!(password_set(SHELL, &change).contains(">Change password<span"));
    }

    /// The script of the sign-up page runs on this page. It stops at the
    /// first element it does not find, so the page has each one it reads.
    #[test]
    fn the_page_has_every_element_that_the_password_script_reads() {
        let page = password_set(SHELL, &PAGE);
        assert!(page.contains("<script nonce=\"n\">(function(){"));
        let mut ids = 0;
        for call in SIGN_UP_PASSWORD.split("getElementById('").skip(1) {
            let id = call.split('\'').next().unwrap_or_default();
            assert!(page.contains(&format!(" id=\"{id}\"")), "no element {id}");
            ids += 1;
        }
        assert!(ids >= 6, "the script reads {ids} elements");
    }
}

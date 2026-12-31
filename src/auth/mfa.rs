//! Terminal prompts for the Microsoft multi-factor (2FA) step that can follow the password.

use chromiumoxide::Page;
use serde::Deserialize;
use std::io::{self, IsTerminal, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::Instant;

use super::microsoft::{js_click, js_fill_input};
use crate::logger::Logger;

/// How long to wait for the page after the password to turn into something we recognize.
const PAGE_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the request for a chosen method may take. Over a lossy connection it can hang for
/// many seconds, and asking again meanwhile would send a second request.
const METHOD_TIMEOUT: Duration = Duration::from_secs(60);
/// Microsoft expires an approval request well before this; it only stops an endless wait.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
const MAX_CODE_ATTEMPTS: usize = 3;
const MAX_METHOD_ATTEMPTS: usize = 3;

const OTHER_WAY: &str = "#signInAnotherWay";
const CODE_INPUT: &str = "input[name=\"otc\"]";
const CODE_SUBMIT: &str = "#idSubmit_SAOTCC_Continue";

/// True while the user is being asked something, so the progress line must not overwrite it.
static PROMPTING: AtomicBool = AtomicBool::new(false);

pub fn is_prompting() -> bool {
    PROMPTING.load(Ordering::Relaxed)
}

struct PromptGuard;

impl PromptGuard {
    fn start() -> Self {
        if !PROMPTING.swap(true, Ordering::Relaxed) {
            eprint!("\r              \r");
        }
        Self
    }
}

impl Drop for PromptGuard {
    fn drop(&mut self) {
        PROMPTING.store(false, Ordering::Relaxed);
    }
}

#[derive(Debug, Deserialize, PartialEq)]
struct Method {
    value: String,
    label: String,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum State {
    /// Still loading, or a page this module does not know.
    Pending,
    /// No second factor (or it is finished): the normal login flow takes over.
    Done,
    /// Microsoft wants the account to register a verification method first.
    Setup,
    Failed {
        message: String,
    },
    Methods {
        methods: Vec<Method>,
        error: String,
    },
    Code {
        message: String,
        error: String,
        other_way: bool,
    },
    Approve {
        message: String,
        number: String,
        other_way: bool,
    },
}

const STATE_JS: &str = r##"(function() {
    const visible = (el) => {
        if (!el || el.classList.contains('moveOffScreen')) return false;
        const style = window.getComputedStyle(el);
        const rect = el.getBoundingClientRect();
        return style.display !== 'none' && style.visibility !== 'hidden'
            && rect.width > 0 && rect.height > 0;
    };
    const find = (selector) => Array.from(document.querySelectorAll(selector)).find(visible);
    const text = (selector) => {
        const el = find(selector);
        return el ? el.innerText.trim().replace(/\s+/g, ' ') : '';
    };
    const state = () => {
        // An empty hostname is about:blank, i.e. still loading.
        if (location.hostname && !/^login\.(microsoftonline|microsoft)\.com$/.test(location.hostname))
            return {kind: 'done'};
        const failed = text('#idDiv_SAASDS_Description, #idDiv_SAASTO_Description');
        if (failed) return {kind: 'failed', message: failed};
        if (find('#idSubmit_ProofUp_Redirect')) return {kind: 'setup'};
        const other_way = !!find('#signInAnotherWay');
        if (find('input[name="otc"]')) return {
            kind: 'code', other_way,
            message: text('#idDiv_SAOTCC_Description'),
            error: text('#idDiv_SAOTCC_ErrorMsg_OTC, #idDiv_SAOTCC_Error, #idSpan_SAOTCC_Error_OTC, .alert-error'),
        };
        const number = text('#idRichContext_DisplaySign');
        const message = text('#idDiv_SAOTCAS_Description');
        if (number || message) return {kind: 'approve', other_way, number, message};
        const methods = Array.from(document.querySelectorAll('[data-value]'))
            .filter((el) => visible(el) && !/fido|cert/i.test(el.dataset.value))
            .map((el) => ({value: el.dataset.value, label: el.innerText.trim().replace(/\s+/g, ' ')}));
        if (methods.length) return {
            kind: 'methods', methods,
            error: text('#idDiv_SAOTCS_ErrorDescription, #idDiv_SAOTCS_Error, .alert-error, [role="alert"]'),
        };
        if (find('#KmsiDescription, #KmsiCheckboxField, #idBtn_Accept') || text('#passwordError'))
            return {kind: 'done'};
        return {kind: 'pending'};
    };
    return JSON.stringify(state());
})()"##;

/// Clicks "Not now" on the "Let's keep your account secure" page; false when it is not offered.
const SKIP_SETUP_JS: &str = r#"(function() {
    const visible = (el) => el && el.getBoundingClientRect().width > 0;
    const known = document.querySelector('#btnAskLater');
    const link = visible(known) ? known : Array.from(document.querySelectorAll('a, button, [role="button"]'))
        .find((el) => visible(el)
            && /^(現在不要|稍後再詢問|稍後再說|not now|ask later|skip for now.*)$/i.test(el.innerText.trim()));
    if (!link) return false;
    link.click();
    return true;
})()"#;

async fn skip_setup(page: &Page) -> bool {
    page.evaluate(SKIP_SETUP_JS)
        .await
        .ok()
        .and_then(|v| v.value().and_then(|v| v.as_bool()))
        .unwrap_or(false)
}

async fn read_state(page: &Page) -> State {
    // Evaluation fails while the page navigates; treat that as still loading.
    page.evaluate(STATE_JS)
        .await
        .ok()
        .and_then(|v| v.value().and_then(|v| v.as_str().map(String::from)))
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or(State::Pending)
}

/// Poll until `ready` accepts the state or the timeout passes; returns the last state seen.
async fn wait_for_state(page: &Page, timeout: Duration, ready: impl Fn(&State) -> bool) -> State {
    let deadline = Instant::now() + timeout;
    loop {
        let state = read_state(page).await;
        if ready(&state) || Instant::now() > deadline {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

fn parse_choice(input: &str, count: usize) -> Option<usize> {
    let choice: usize = input.trim().parse().ok()?;
    (1..=count).contains(&choice).then(|| choice - 1)
}

fn parse_code(input: &str) -> Option<String> {
    let code: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    ((4..=10).contains(&code.len()) && code.chars().all(|c| c.is_ascii_digit())).then_some(code)
}

/// Ask until `parse` accepts the answer. Reads on a blocking thread so the browser stays alive.
async fn ask<T>(prompt: &str, parse: impl Fn(&str) -> Option<T>) -> anyhow::Result<T> {
    loop {
        eprint!("{prompt}");
        io::stderr().flush()?;
        let (read, input) = tokio::task::spawn_blocking(|| {
            let mut input = String::new();
            io::stdin().read_line(&mut input).map(|read| (read, input))
        })
        .await??;
        if read == 0 {
            anyhow::bail!("Two-factor authentication was cancelled.");
        }
        if let Some(value) = parse(&input) {
            return Ok(value);
        }
        eprintln!("Invalid input, please try again.");
    }
}

/// Without a terminal only an app approval works: it needs no typing, just the number shown.
fn approval_method(methods: &[Method]) -> Option<usize> {
    methods
        .iter()
        .position(|m| m.value.contains("Notification"))
}

async fn choose_method(page: &Page, methods: &[Method], interactive: bool) -> anyhow::Result<()> {
    let index = if !interactive {
        approval_method(methods).ok_or_else(|| {
            anyhow::anyhow!("Two-factor authentication requires an interactive terminal.")
        })?
    } else if methods.len() == 1 {
        0
    } else {
        eprintln!("Two-factor authentication required. Choose a verification method:");
        for (i, method) in methods.iter().enumerate() {
            eprintln!("  {}) {}", i + 1, method.label);
        }
        ask(&format!("Select [1-{}]: ", methods.len()), |input| {
            parse_choice(input, methods.len())
        })
        .await?
    };
    let value = methods[index].value.replace(['"', '\\'], "");
    js_click(page, &format!("[data-value=\"{value}\"]")).await
}

/// Microsoft opens the default method directly; go back to the full list.
async fn open_method_list(page: &Page) -> anyhow::Result<()> {
    js_click(page, OTHER_WAY).await?;
    wait_for_state(page, Duration::from_secs(5), |s| {
        matches!(s, State::Methods { .. })
    })
    .await;
    Ok(())
}

/// Walk the user through the Microsoft second factor. Returns right away when there is none.
pub(super) async fn complete_if_required(page: &Page, log: &Logger) -> anyhow::Result<()> {
    let interactive = io::stdin().is_terminal();
    let mut method_chosen = false;
    let mut method_attempts = 0;
    let mut setup_skipped = false;
    let mut shown_number: Option<String> = None;
    let mut code_attempts = 0;
    let mut guard: Option<PromptGuard> = None;
    let mut give_up = Instant::now() + TOTAL_TIMEOUT;

    loop {
        let state = wait_for_state(page, PAGE_TIMEOUT, |s| *s != State::Pending).await;
        if Instant::now() > give_up {
            anyhow::bail!("Two-factor authentication timed out. Run `openape login` again.");
        }
        if !matches!(state, State::Pending | State::Done) {
            guard.get_or_insert_with(PromptGuard::start);
        }

        match state {
            State::Done => return Ok(()),
            State::Pending => {
                let title = page.get_title().await.ok().flatten().unwrap_or_default();
                log.info(&format!("No two-factor page recognized (title: {title})."));
                return Ok(());
            }
            State::Setup => {
                if setup_skipped || !skip_setup(page).await {
                    anyhow::bail!(
                        "Microsoft requires this account to set up a verification method. \
                         Sign in to iLearning in a normal browser once to register one, then run `openape login` again."
                    );
                }
                setup_skipped = true;
                log.info("Skipped the request to add another verification method.");
                wait_for_state(page, METHOD_TIMEOUT, |s| {
                    !matches!(s, State::Pending | State::Setup)
                })
                .await;
            }
            State::Failed { message } => {
                anyhow::bail!("Two-factor authentication failed: {message}")
            }
            State::Code {
                other_way: true, ..
            } if !method_chosen => {
                method_chosen = true;
                open_method_list(page).await?;
            }
            State::Approve {
                other_way: true, ..
            } if !method_chosen && interactive => {
                method_chosen = true;
                open_method_list(page).await?;
            }
            State::Methods { methods, error } => {
                let reason = if error.is_empty() {
                    "Microsoft did not respond."
                } else {
                    &error
                };
                if method_attempts == MAX_METHOD_ATTEMPTS {
                    anyhow::bail!("Two-factor authentication failed: {reason}");
                }
                if method_attempts > 0 {
                    eprintln!("{reason} Trying again.");
                }
                method_attempts += 1;
                method_chosen = true;
                shown_number = None;
                choose_method(page, &methods, interactive).await?;
                give_up = Instant::now() + TOTAL_TIMEOUT;
                eprintln!("Contacting Microsoft...");
                // Give an error from the previous attempt time to disappear.
                tokio::time::sleep(Duration::from_secs(2)).await;
                wait_for_state(page, METHOD_TIMEOUT, |s| match s {
                    State::Pending => false,
                    State::Methods { error, .. } => !error.is_empty(),
                    _ => true,
                })
                .await;
            }
            State::Approve {
                message, number, ..
            } => {
                // The number can render a moment after the text, so print again when it changes.
                if shown_number.as_ref() != Some(&number) {
                    if number.is_empty() {
                        eprintln!("{message}");
                    } else {
                        eprintln!("Enter this number in Microsoft Authenticator: {number}");
                    }
                    eprintln!("Waiting for approval...");
                    shown_number = Some(number);
                }
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            State::Code { message, error, .. } => {
                if !interactive {
                    anyhow::bail!("Two-factor authentication requires an interactive terminal.");
                }
                if code_attempts > 0 {
                    eprintln!(
                        "{}",
                        if error.is_empty() {
                            "The code was not accepted."
                        } else {
                            &error
                        }
                    );
                }
                if code_attempts == MAX_CODE_ATTEMPTS {
                    anyhow::bail!("Two-factor authentication failed: too many wrong codes.");
                }
                if code_attempts == 0 && !message.is_empty() {
                    eprintln!("{message}");
                }
                code_attempts += 1;
                let code = ask("Verification code: ", parse_code).await?;
                give_up = Instant::now() + TOTAL_TIMEOUT;
                js_fill_input(page, CODE_INPUT, &code, log).await?;
                js_click(page, CODE_SUBMIT).await?;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                wait_for_state(
                    page,
                    PAGE_TIMEOUT,
                    |s| !matches!(s, State::Code { error, .. } if error.is_empty()),
                )
                .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{close_browser, find_browser_paths, launch_browser};

    #[test]
    fn parses_menu_choice() {
        assert_eq!(parse_choice(" 2\r\n", 3), Some(1));
        assert_eq!(parse_choice("0", 3), None);
        assert_eq!(parse_choice("4", 3), None);
        assert_eq!(parse_choice("", 3), None);
    }

    #[test]
    fn parses_verification_code() {
        assert_eq!(parse_code(" 123 456\r\n").as_deref(), Some("123456"));
        assert_eq!(parse_code("12345a"), None);
        assert_eq!(parse_code(""), None);
    }

    /// Needs a local browser: `cargo test -- --ignored`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn recognizes_microsoft_pages() {
        let launched = launch_browser(&find_browser_paths()[0], true, None)
            .await
            .unwrap();
        let page = &launched.page;

        for (html, expected) in [
            ("<p>loading</p>", State::Pending),
            ("<input id=KmsiCheckboxField type=checkbox>", State::Done),
            (
                "<button id=idSubmit_ProofUp_Redirect>Next</button>",
                State::Setup,
            ),
            (
                "<div id=idDiv_SAASDS_Description>Request denied</div>",
                State::Failed {
                    message: "Request denied".into(),
                },
            ),
            (
                "<div id=idDiv_SAOTCAS_Description>Open the app</div>\
                 <div id=idRichContext_DisplaySign>42</div><a id=signInAnotherWay href=#>x</a>",
                State::Approve {
                    message: "Open the app".into(),
                    number: "42".into(),
                    other_way: true,
                },
            ),
            (
                "<div id=idDiv_SAOTCC_Description>Enter code</div><input name=otc>\
                 <span id=idSpan_SAOTCC_Error_OTC style='display:none'>old</span>",
                State::Code {
                    message: "Enter code".into(),
                    error: String::new(),
                    other_way: false,
                },
            ),
        ] {
            page.set_content(html).await.unwrap();
            assert_eq!(read_state(page).await, expected, "{html}");
        }

        page.set_content(
            "<div class=alert-error>Try again</div><div data-value=FidoKey>Passkey</div>\
             <div data-value=PhoneAppOTP onclick=\"document.body.innerHTML='<input name=otc>'\">Use a code</div>",
        )
        .await
        .unwrap();
        let State::Methods { methods, error } = read_state(page).await else {
            panic!("method list not recognized");
        };
        assert_eq!(
            methods,
            [Method {
                value: "PhoneAppOTP".into(),
                label: "Use a code".into()
            }]
        );
        assert_eq!(error, "Try again");
        assert_eq!(approval_method(&methods), None);
        choose_method(page, &methods, true).await.unwrap();
        assert!(matches!(read_state(page).await, State::Code { .. }));

        assert!(!skip_setup(page).await);
        page.set_content(
            "<a onclick=\"document.body.innerHTML='<input id=KmsiCheckboxField>'\">現在不要</a>\
             <button id=idSubmit_ProofUp_Redirect>Next</button>",
        )
        .await
        .unwrap();
        assert_eq!(read_state(page).await, State::Setup);
        assert!(skip_setup(page).await);
        assert_eq!(read_state(page).await, State::Done);

        close_browser(launched).await;
    }
}

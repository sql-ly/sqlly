//! Slack: an incoming webhook for text, or an app's bot token when files
//! (a chart) should come along. Incoming webhooks cannot carry files.

use serde_json::{Value, json};

use super::secret::{SlackBot, SlackSecret};
use super::webhook::{client, judge, no_answer, post, retry_after};
use super::{DeliveryError, Failed, Message, layout, secret};
use crate::report::markdown;

/// Longest text sent in one message. Slack cuts very long text by itself,
/// without saying so.
const MAX_TEXT: usize = 12_000;

fn text(message: &Message, files_follow: bool) -> String {
    let mut parts = vec![format!("*{}*", layout::slack_escape(&message.title))];
    let mut length = parts[0].len();
    let mut cut = false;
    for part in layout::slack(&markdown::parse(&message.markdown).blocks) {
        // Whole parts only: half a code block would change what follows.
        if length + part.len() > MAX_TEXT {
            cut = true;
            break;
        }
        length += part.len();
        parts.push(part);
    }
    if cut {
        parts.push("_The rest is too long for a Slack message._".into());
    }
    if let Some(link) = message
        .link
        .as_deref()
        .and_then(crate::report::text::safe_link)
    {
        parts.push(format!("<{}>", layout::slack_escape(&link)));
    }
    if !files_follow && !message.attachments.is_empty() {
        let names: Vec<String> = message
            .attachments
            .iter()
            .map(|a| layout::slack_escape(&a.file_name))
            .collect();
        parts.push(format!(
            "_Not attached: {}. A Slack webhook cannot carry files; use a Slack app token for that._",
            names.join(", ")
        ));
    }
    parts.join("\n\n")
}

/// Slack's own answer: HTTP 200 also carries failures, as `"ok": false`.
fn read_answer(body: &Value) -> Result<(), Failed> {
    if body["ok"].as_bool() == Some(true) {
        return Ok(());
    }
    let code: String = body["error"]
        .as_str()
        .unwrap_or("no reason given")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | ' '))
        .take(80)
        .collect();
    // Slack may have posted before it failed with one of these.
    if matches!(
        code.as_str(),
        "internal_error" | "fatal_error" | "request_timeout"
    ) {
        return Err(DeliveryError::Unknown(format!("Slack answered {code}")).into());
    }
    Err(DeliveryError::Refused(format!("Slack answered {code}")).into())
}

/// Call a Web API method. `visible` is false for the steps that nobody in
/// Slack sees, so a lost answer there still means "not sent".
async fn call(
    bot: &SlackBot,
    request: reqwest::RequestBuilder,
    visible: bool,
) -> Result<Value, Failed> {
    let outcome = async {
        let response = request
            .bearer_auth(&bot.token)
            .send()
            .await
            .map_err(no_answer)?;
        judge(response.status().as_u16(), retry_after(&response))?;
        let body: Value = response
            .json()
            .await
            .map_err(|_| DeliveryError::Unknown("Slack's answer could not be read".into()))?;
        read_answer(&body)?;
        Ok(body)
    }
    .await;
    outcome.map_err(|failed: Failed| if visible { failed } else { unseen(failed) })
}

fn unseen(failed: Failed) -> Failed {
    match failed.error {
        DeliveryError::Unknown(reason) => DeliveryError::NotSent(reason).into(),
        _ => failed,
    }
}

/// Slack names the upload address; it must be Slack's own.
fn upload_url(text: &str) -> Result<reqwest::Url, DeliveryError> {
    let url = super::webhook::check_url(text, false)?;
    let slacks = url
        .host_str()
        .is_some_and(|host| host == "slack.com" || host.ends_with(".slack.com"));
    if slacks {
        Ok(url)
    } else {
        Err(DeliveryError::NotSent(
            "Slack named an upload address outside slack.com".into(),
        ))
    }
}

async fn send_as_bot(bot: &SlackBot, message: &Message) -> Result<(), Failed> {
    const API: &str = "https://slack.com/api";
    let http = client(false)?;
    if message.attachments.is_empty() {
        let request = http
            .post(format!("{API}/chat.postMessage"))
            .json(&json!({"channel": bot.channel, "text": text(message, true)}));
        return call(bot, request, true).await.map(|_| ());
    }
    let mut files = Vec::new();
    for file in &message.attachments {
        let mut address = reqwest::Url::parse(&format!("{API}/files.getUploadURLExternal"))
            .map_err(|e| DeliveryError::NotSent(e.to_string()))?;
        address
            .query_pairs_mut()
            .append_pair("filename", &file.file_name)
            .append_pair("length", &file.bytes.len().to_string());
        let place = call(bot, http.get(address), false).await?;
        let (Some(url), Some(id)) = (place["upload_url"].as_str(), place["file_id"].as_str())
        else {
            return Err(DeliveryError::NotSent("Slack gave no upload address".into()).into());
        };
        let response = http
            .post(upload_url(url)?)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .body(file.bytes.clone())
            .send()
            .await
            .map_err(|e| unseen(no_answer(e)))?;
        judge(response.status().as_u16(), retry_after(&response)).map_err(unseen)?;
        files.push(json!({"id": id, "title": file.file_name}));
    }
    // Only this step posts, once, with the text and every file.
    let request = http
        .post(format!("{API}/files.completeUploadExternal"))
        .json(&json!({
            "files": files,
            "channel_id": bot.channel,
            "initial_comment": text(message, true),
        }));
    call(bot, request, true).await.map(|_| ())
}

pub(super) async fn send(saved: &str, message: &Message) -> Result<(), Failed> {
    match secret::slack(saved)? {
        SlackSecret::Webhook(endpoint) => {
            let payload = json!({"text": text(message, false)});
            post(&endpoint.url, &payload, endpoint.allow_private).await
        }
        SlackSecret::Bot(bot) => send_as_bot(&bot, message).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delivery::Attachment;

    fn message() -> Message {
        Message {
            title: "Orders <!here>".into(),
            markdown: "Late orders: **3**".into(),
            link: Some("https://example.com/a?b=1&c=2".into()),
            attachments: vec![Attachment {
                file_name: "chart.png".into(),
                media_type: "image/png".into(),
                bytes: vec![1],
            }],
        }
    }

    #[test]
    fn a_webhook_message_says_what_it_could_not_carry() {
        let sent = text(&message(), false);
        assert!(sent.contains("Not attached: chart.png"), "{sent}");
        assert!(!sent.contains("<!here>"), "{sent}");
        assert!(
            sent.contains("<https://example.com/a?b=1&amp;c=2>"),
            "{sent}"
        );
        assert!(!text(&message(), true).contains("Not attached"));
    }

    #[test]
    fn long_text_is_cut_out_loud() {
        let mut long = message();
        long.markdown = format!("short\n\n{}", "x".repeat(MAX_TEXT));
        let sent = text(&long, true);
        assert!(sent.len() < MAX_TEXT);
        assert!(sent.contains("too long for a Slack message"), "{sent}");
    }

    #[test]
    fn a_two_hundred_with_ok_false_is_a_failure() {
        assert!(read_answer(&json!({"ok": true})).is_ok());
        let refused = read_answer(&json!({"ok": false, "error": "not_in_channel"})).unwrap_err();
        assert_eq!(
            refused.error,
            DeliveryError::Refused("Slack answered not_in_channel".into())
        );
        let unknown = read_answer(&json!({"ok": false, "error": "internal_error"})).unwrap_err();
        assert!(matches!(unknown.error, DeliveryError::Unknown(_)));
    }

    #[test]
    fn files_go_only_to_slack() {
        assert!(upload_url("https://files.slack.com/upload/v1/x").is_ok());
        for elsewhere in [
            "https://files.slack.com.evil.example/x",
            "https://evilslack.com/x",
            "http://files.slack.com/x",
        ] {
            assert!(upload_url(elsewhere).is_err(), "{elsewhere}");
        }
    }
}

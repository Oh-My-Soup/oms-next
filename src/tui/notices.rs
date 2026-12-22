//! Notice lines in the transcript.

use oms_frontend_tui::{InteractiveRuntimeUpdate, NoticeLevel};
use tokio::sync::mpsc;

pub(super) fn collapse_single_line(raw: &str) -> String {
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
pub(super) async fn send_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let _ = tx
        .send(InteractiveRuntimeUpdate::Notice {
            level,
            code: code.to_owned(),
            message: collapse_single_line(message),
        })
        .await;
}

#[expect(
    clippy::let_underscore_must_use,
    reason = "a closed UI receiver means the session is shutting down"
)]
pub(super) async fn send_multiline_notice(
    tx: &mpsc::Sender<InteractiveRuntimeUpdate>,
    level: NoticeLevel,
    code: &str,
    message: &str,
) {
    let mut sent_any = false;
    for line in message
        .lines()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        sent_any = true;
        let _ = tx
            .send(InteractiveRuntimeUpdate::Notice {
                level,
                code: code.to_owned(),
                message: line.to_owned(),
            })
            .await;
    }
    if !sent_any {
        send_notice(tx, level, code, message).await;
    }
}

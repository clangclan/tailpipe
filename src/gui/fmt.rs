//! Numbers and times as the GUI shows them.

use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

/// No override: [`time`] uses the PC's time zone.
const NO_OFFSET: i32 = i32::MIN;
static TIME_ZONE: AtomicI32 = AtomicI32::new(NO_OFFSET);

/// Show times at a fixed UTC offset (in seconds east, e.g. `9 * 3600` for KST) instead of the
/// PC's time zone; `None` goes back to the PC's. For pictures that must look the same on any PC.
pub fn set_time_zone(offset_secs: Option<i32>) {
    TIME_ZONE.store(offset_secs.unwrap_or(NO_OFFSET), Ordering::Relaxed);
}

/// `532 B`, `12.4 KB`, `3.1 MB`, `1.25 GB` (binary units, like Windows Explorer).
pub fn size(b: u64) -> String {
    const K: f64 = 1024.0;
    let f = b as f64;
    if b < 1024 {
        format!("{b} B")
    } else if f < K * K {
        format!("{:.1} KB", f / K)
    } else if f < K * K * K {
        format!("{:.1} MB", f / (K * K))
    } else if f < K * K * K * K {
        format!("{:.2} GB", f / (K * K * K))
    } else {
        format!("{:.2} TB", f / (K * K * K * K))
    }
}

/// `1,234,567` (thousands separated by commas).
pub fn count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// A folder's size: `3.1 MB`, also while the walk goes on (a spinner is drawn beside a growing
/// total), and `≥ 3.1 MB` for a finished lower bound (some folders could not be read).
pub fn dir_size(s: &crate::dirsize::DirSize) -> String {
    if s.done && s.partial { format!("≥ {}", size(s.bytes)) } else { size(s.bytes) }
}

/// What not counting every folder means, for the hover text.
pub const PARTIAL_NOTE: &str = "읽을 수 없는 폴더가 있어 일부만 셌습니다";

/// The hover text of a folder size: the file count, and the note when it is a lower bound.
pub fn dir_size_tip(s: &crate::dirsize::DirSize) -> String {
    let files = format!("파일 {}개", count(s.files));
    if s.partial { format!("{files}\n{PARTIAL_NOTE}") } else { files }
}

/// `910 MB/s`
pub fn speed(bytes_per_s: f64) -> String {
    let b = bytes_per_s.max(0.0);
    if b < 1024.0 * 1024.0 {
        format!("{:.0} KB/s", b / 1024.0)
    } else if b < 1024.0 * 1024.0 * 1024.0 {
        format!("{:.0} MB/s", b / (1024.0 * 1024.0))
    } else {
        format!("{:.2} GB/s", b / (1024.0 * 1024.0 * 1024.0))
    }
}

/// `2026-12-04 13:05` in local time (or the [`set_time_zone`] offset); empty for an unknown time.
pub fn time(mtime_ns: i64) -> String {
    use chrono::{LocalResult, TimeZone};
    fn show<Tz: TimeZone>(r: LocalResult<chrono::DateTime<Tz>>) -> String
    where
        Tz::Offset: std::fmt::Display,
    {
        match r {
            LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => t.format("%Y-%m-%d %H:%M").to_string(),
            LocalResult::None => String::new(),
        }
    }
    if mtime_ns <= 0 {
        return String::new();
    }
    let secs = mtime_ns.div_euclid(1_000_000_000);
    match chrono::FixedOffset::east_opt(TIME_ZONE.load(Ordering::Relaxed)) {
        Some(tz) => show(tz.timestamp_opt(secs, 0)),
        None => show(chrono::Local.timestamp_opt(secs, 0)),
    }
}

/// `5초`, `1분 20초`, `2시간 3분`
pub fn eta(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}초")
    } else if s < 3600 {
        format!("{}분 {}초", s / 60, s % 60)
    } else {
        format!("{}시간 {}분", s / 3600, (s % 3600) / 60)
    }
}

/// An error as one Korean line for the window.
pub fn error(e: &anyhow::Error) -> String {
    use crate::proto::status;
    use std::io::ErrorKind;
    if let Some(b) = e.chain().find_map(|c| c.downcast_ref::<crate::bench::BenchError>()) {
        use crate::bench::BenchError;
        return match b {
            BenchError::Busy => "상대가 다른 전송 중이라 측정할 수 없습니다".into(),
            BenchError::Denied(m) => format!("상대 PC가 측정을 거부했습니다: {m}"),
            BenchError::Unsupported(_) => "상대 Tailpipe가 측정을 지원하지 않습니다(0.4.0 이상 필요)".into(),
        };
    }
    if let Some(r) = e.downcast_ref::<crate::client::Refused>() {
        return match r.status {
            status::AUTH_FAILED => "연결 키가 다릅니다. 설정에서 같은 키를 넣으세요.".into(),
            status::VERSION_MISMATCH => "두 PC의 Tailpipe 버전이 맞지 않습니다. 같은 버전으로 맞추세요.".into(),
            status::BAD_PATH => "폴더를 찾을 수 없습니다.".into(),
            status::DENIED => "상대 PC에서 이 작업을 허용하지 않았습니다.".into(),
            status::BUSY => "상대 PC에서 다른 전송이 진행 중입니다. 잠시 후 다시 시도하세요.".into(),
            _ if r.is_old_server() => "상대 PC의 Tailpipe가 오래된 버전입니다.".into(),
            _ => format!("상대 PC에서 오류가 났습니다 ({}).", r.message),
        };
    }
    if let Some(io) = e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
        let text = match io.kind() {
            ErrorKind::ConnectionRefused
            | ErrorKind::TimedOut
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable => "연결할 수 없습니다 (상대 PC가 꺼져 있거나 Tailpipe가 실행 중이 아님).",
            ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::UnexpectedEof => {
                "연결이 끊어졌습니다. 다시 시도하세요."
            }
            ErrorKind::NotFound => "폴더나 파일을 찾을 수 없습니다.",
            ErrorKind::PermissionDenied => "접근 권한이 없습니다.",
            _ => "",
        };
        if !text.is_empty() {
            return text.to_string();
        }
    }
    if e.downcast_ref::<crate::client::ServerUnverified>().is_some() {
        return "상대 PC의 연결 키가 이 PC와 다릅니다 (또는 Tailpipe가 아닌 프로그램입니다). 아무것도 보내지 않았습니다."
            .into();
    }
    let text = format!("{e:#}");
    if let Some(why) = text.strip_prefix(crate::session::PEER_FAILED) {
        return if why.contains("shutting down") {
            "상대 PC의 Tailpipe가 종료되어 전송이 중단되었습니다. 다시 시도하세요.".into()
        } else {
            format!("상대 PC에서 오류가 나서 전송이 중단되었습니다 ({}).", why.trim())
        };
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(size(532), "532 B");
        assert_eq!(size(12_698), "12.4 KB");
        assert_eq!(size(3 * 1024 * 1024 + 100_000), "3.1 MB");
        assert_eq!(speed(910.0 * 1024.0 * 1024.0), "910 MB/s");
        assert_eq!(eta(Duration::from_secs(80)), "1분 20초");
        assert_eq!(eta(Duration::from_secs(7380)), "2시간 3분");
        assert_eq!(time(0), "");
        assert_eq!(time(1_000_000_000_000_000_000).len(), "2001-09-09 01:46".len());
    }

    #[test]
    fn counts_and_folder_sizes() {
        use crate::dirsize::DirSize;
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1_000), "1,000");
        assert_eq!(count(1_234_567), "1,234,567");
        assert_eq!(dir_size(&DirSize { bytes: 12_698, files: 3, done: true, partial: false }), "12.4 KB");
        // A growing total is the number alone (the spinner beside it says it grows), never the
        // "…" of a cut-off name; a lower bound says so.
        assert_eq!(dir_size(&DirSize { bytes: 12_698, files: 3, done: false, partial: false }), "12.4 KB");
        assert_eq!(dir_size(&DirSize { bytes: 12_698, files: 3, done: true, partial: true }), "≥ 12.4 KB");
        assert!(!dir_size(&DirSize { bytes: 1 << 30, files: 3, done: false, partial: true }).contains('…'));
    }

    #[test]
    fn folder_size_tips_count_files_and_say_when_partial() {
        use crate::dirsize::DirSize;
        assert_eq!(dir_size_tip(&DirSize { bytes: 1, files: 1_234, done: true, partial: false }), "파일 1,234개");
        assert_eq!(
            dir_size_tip(&DirSize { bytes: 1, files: 7, done: true, partial: true }),
            "파일 7개\n읽을 수 없는 폴더가 있어 일부만 셌습니다"
        );
    }

    #[test]
    fn new_session_errors_read_in_korean() {
        let e = anyhow::Error::new(crate::client::ServerUnverified { host: "nas".into() });
        assert!(error(&e).starts_with("상대 PC의 연결 키가"), "{}", error(&e));
        let e = crate::session::peer_failed("session aborted: server is shutting down");
        assert!(error(&e).contains("종료되어"), "{}", error(&e));
        let e = crate::session::peer_failed("disk full");
        assert_eq!(error(&e), "상대 PC에서 오류가 나서 전송이 중단되었습니다 (disk full).");
    }

    #[test]
    fn measurement_errors_read_in_korean() {
        use crate::bench::BenchError;
        let busy = anyhow::Error::new(BenchError::Busy).context("bench upload 1 stream(s)");
        assert_eq!(error(&busy), "상대가 다른 전송 중이라 측정할 수 없습니다");
        let denied = anyhow::Error::new(BenchError::Denied("nothing is shared".into()));
        assert_eq!(error(&denied), "상대 PC가 측정을 거부했습니다: nothing is shared");
        let old = anyhow::Error::new(BenchError::Unsupported("unknown operation 4".into())).context("bench");
        assert_eq!(error(&old), "상대 Tailpipe가 측정을 지원하지 않습니다(0.4.0 이상 필요)");
    }

    #[test]
    fn time_zone_override_fixes_the_clock() {
        // 2026-11-26 09:30 UTC, whatever zone this PC is in.
        const T: i64 = 1_795_685_400_000_000_000;
        set_time_zone(Some(9 * 3600));
        assert_eq!(time(T), "2026-11-26 18:30");
        set_time_zone(Some(-5 * 3600));
        assert_eq!(time(T), "2026-11-26 04:30");
        set_time_zone(Some(0));
        assert_eq!(time(T), "2026-11-26 09:30");
        set_time_zone(None);
        assert_eq!(time(T).len(), "2026-11-26 09:30".len());
    }

    #[test]
    fn errors_read_in_korean() {
        use crate::client::Refused;
        use crate::proto::status;
        let refused = |st: u8, msg: &str| {
            anyhow::Error::new(Refused { host: "nas".into(), status: st, message: msg.into() }).context("list")
        };
        assert_eq!(error(&refused(status::AUTH_FAILED, "")), "연결 키가 다릅니다. 설정에서 같은 키를 넣으세요.");
        assert!(error(&refused(status::BUSY, "")).contains("진행 중"));
        assert_eq!(error(&refused(status::INTERNAL, "unknown operation 3")), "상대 PC의 Tailpipe가 오래된 버전입니다.");
        assert_eq!(error(&refused(status::DENIED, "x")), "상대 PC에서 이 작업을 허용하지 않았습니다.");
        assert_eq!(error(&refused(status::BAD_PATH, "no such folder")), "폴더를 찾을 수 없습니다.");
        let io = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)).context("connect");
        assert_eq!(error(&io), "연결할 수 없습니다 (상대 PC가 꺼져 있거나 Tailpipe가 실행 중이 아님).");
        let io = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert!(error(&io).contains("찾을 수 없습니다"));
        assert_eq!(error(&anyhow::anyhow!("odd")), "odd");
    }
}

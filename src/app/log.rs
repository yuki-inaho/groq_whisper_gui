//! デバッグログのバッファ。上限を超えたら古い行から捨てる。

/// 保持する最大行数。
const MAX_LOG_LINES: usize = 200;

#[derive(Debug, Default)]
pub(super) struct LogBuffer {
    lines: Vec<String>,
}

impl LogBuffer {
    /// 現在時刻 (`HH:MM:SS`) を付けて 1 行追加する。
    pub(super) fn push(&mut self, message: &str) {
        let timestamp = chrono::Local::now().format("%H:%M:%S").to_string();
        self.push_at(&timestamp, message);
    }

    /// 時刻を引数で受け取る本体 (テストで時刻に依存しないため)。改行は空白へ置き換えて 1 行にする。
    fn push_at(&mut self, timestamp: &str, message: &str) {
        self.lines
            .push(format!("{timestamp} | {}", message.replace('\n', " ")));
        if self.lines.len() > MAX_LOG_LINES {
            let overflow = self.lines.len() - MAX_LOG_LINES;
            self.lines.drain(0..overflow);
        }
    }

    /// 表示用に、全行を改行でつなげる。
    pub(super) fn joined(&self) -> String {
        self.lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_buffer_keeps_last_200_lines() {
        let mut buffer = LogBuffer::default();
        for index in 0..250 {
            buffer.push_at("12:00:00", &format!("message {index}"));
        }

        let joined = buffer.joined();
        let lines: Vec<&str> = joined.split('\n').collect();
        assert_eq!(lines.len(), MAX_LOG_LINES);
        // 古い 50 行 (0..50) が捨てられ、新しい側が残る。
        assert_eq!(lines[0], "12:00:00 | message 50");
        assert_eq!(lines[MAX_LOG_LINES - 1], "12:00:00 | message 249");
    }

    #[test]
    fn log_buffer_flattens_newlines() {
        let mut buffer = LogBuffer::default();
        buffer.push_at("01:02:03", "first\nsecond\nthird");

        assert_eq!(buffer.joined(), "01:02:03 | first second third");
    }
}

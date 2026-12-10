//! 手動コピー要求を「いつ実行するか」だけを決める純粋ロジック。
//!
//! - GUI (egui) やクリップボード (arboard) には依存しない。判定結果を返すだけで、
//!   実際のコピーや画面更新は呼び出し側が行う。
//! - トグル「転写中のコピーは完了まで保留」の状態と、保留中のコピー予約を持つ。
//! - 状態は永続化しない。`CopyGuard::default()` は常に ON・予約なしで始まる。
//! - 予約を実行できない場合（転写失敗・トグル OFF）に、前回の結果へ黙って
//!   fallback しない。予約を取り消したかどうかを戻り値で呼び出し側へ伝え、
//!   ログへ明示させる。

/// 手動コピー要求への判定結果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyRequestDecision {
    /// 直ちに現在の転写結果をコピーする（現行挙動）。
    CopyNow,
    /// 転写完了まで保留する（前回結果はコピーしない）。
    Defer,
}

/// 転写成功時のクリップボード反映方法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SuccessCopy {
    /// コピーしない（自動反映無効かつ予約なし）。
    Skip,
    /// 自動反映設定によりコピーする（現行挙動）。
    Auto,
    /// 保留していた手動コピー予約を新しい結果で実行する。
    Reserved,
}

impl SuccessCopy {
    /// クリップボードへ書き込むべきなら true。
    pub fn should_copy(self) -> bool {
        !matches!(self, Self::Skip)
    }
}

/// 「転写中のコピーは完了まで保留」トグルと予約状態。永続化しない。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopyGuard {
    enabled: bool,
    pending: bool,
}

impl Default for CopyGuard {
    /// 既定は ON・予約なし。
    fn default() -> Self {
        Self {
            enabled: true,
            pending: false,
        }
    }
}

impl CopyGuard {
    /// トグルが ON なら true。
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 転写完了待ちのコピー予約があれば true。
    pub fn is_pending(&self) -> bool {
        self.pending
    }

    /// トグル変更。OFF にした時点で予約があれば取り消し、取り消した場合 true を返す。
    pub fn set_enabled(&mut self, enabled: bool) -> bool {
        self.enabled = enabled;
        !enabled && self.take_pending()
    }

    /// 手動コピー要求。enabled && transcribing なら予約して Defer、それ以外は CopyNow。
    pub fn request_copy(&mut self, transcribing: bool) -> CopyRequestDecision {
        if self.enabled && transcribing {
            self.pending = true;
            CopyRequestDecision::Defer
        } else {
            CopyRequestDecision::CopyNow
        }
    }

    /// 転写成功時。予約があれば Reserved（予約を消費）、なければ auto_copy に応じ Auto/Skip。
    pub fn resolve_success(&mut self, auto_copy: bool) -> SuccessCopy {
        if self.take_pending() {
            SuccessCopy::Reserved
        } else if auto_copy {
            SuccessCopy::Auto
        } else {
            SuccessCopy::Skip
        }
    }

    /// 転写失敗時。予約があれば破棄して true を返す（旧結果へ fallback しない）。
    pub fn resolve_failure(&mut self) -> bool {
        self.take_pending()
    }

    /// 予約を取り出して消す。予約があったかどうかを返す。
    fn take_pending(&mut self) -> bool {
        std::mem::take(&mut self.pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 「ON で転写中にコピーを要求した」状態（予約あり）を公開 API だけで作る。
    fn guard_with_pending() -> CopyGuard {
        let mut guard = CopyGuard::default();
        assert_eq!(guard.request_copy(true), CopyRequestDecision::Defer);
        assert!(guard.is_pending());
        guard
    }

    #[test]
    fn default_guard_is_enabled_without_pending() {
        let guard = CopyGuard::default();

        assert!(guard.is_enabled());
        assert!(!guard.is_pending());
    }

    #[test]
    fn enabled_guard_defers_copy_while_transcribing() {
        let mut guard = CopyGuard::default();

        assert_eq!(guard.request_copy(true), CopyRequestDecision::Defer);
        assert!(guard.is_pending());
    }

    #[test]
    fn repeated_requests_while_transcribing_stay_deferred() {
        let mut guard = CopyGuard::default();

        assert_eq!(guard.request_copy(true), CopyRequestDecision::Defer);
        assert_eq!(guard.request_copy(true), CopyRequestDecision::Defer);
        assert!(guard.is_pending());

        // 予約は 1 件だけ: 1 回の成功で消費され、2 回目の成功には残らない。
        assert_eq!(guard.resolve_success(false), SuccessCopy::Reserved);
        assert_eq!(guard.resolve_success(false), SuccessCopy::Skip);
    }

    #[test]
    fn enabled_guard_copies_now_when_not_transcribing() {
        let mut guard = CopyGuard::default();

        assert_eq!(guard.request_copy(false), CopyRequestDecision::CopyNow);
        assert!(!guard.is_pending());
    }

    #[test]
    fn disabled_guard_always_copies_now() {
        let mut guard = CopyGuard::default();
        guard.set_enabled(false);

        assert_eq!(guard.request_copy(true), CopyRequestDecision::CopyNow);
        assert!(!guard.is_pending());
    }

    #[test]
    fn success_with_pending_copies_even_if_auto_copy_disabled() {
        let mut guard = guard_with_pending();

        let decision = guard.resolve_success(false);

        assert_eq!(decision, SuccessCopy::Reserved);
        assert!(decision.should_copy());
    }

    #[test]
    fn success_with_pending_and_auto_copy_reports_reserved() {
        let mut guard = guard_with_pending();

        assert_eq!(guard.resolve_success(true), SuccessCopy::Reserved);
    }

    #[test]
    fn success_clears_pending() {
        let mut guard = guard_with_pending();

        guard.resolve_success(false);

        assert!(!guard.is_pending());
    }

    #[test]
    fn success_without_pending_follows_auto_copy() {
        let mut guard = CopyGuard::default();

        let auto = guard.resolve_success(true);
        assert_eq!(auto, SuccessCopy::Auto);
        assert!(auto.should_copy());

        let skip = guard.resolve_success(false);
        assert_eq!(skip, SuccessCopy::Skip);
        assert!(!skip.should_copy());
    }

    #[test]
    fn failure_discards_pending_and_reports_it() {
        let mut guard = guard_with_pending();

        assert!(guard.resolve_failure());
        assert!(!guard.is_pending());
    }

    #[test]
    fn failure_without_pending_reports_nothing() {
        let mut guard = CopyGuard::default();

        assert!(!guard.resolve_failure());
    }

    #[test]
    fn disabling_guard_cancels_pending_and_reports_it() {
        let mut guard = guard_with_pending();

        assert!(guard.set_enabled(false));
        assert!(!guard.is_pending());
        assert!(!guard.is_enabled());
    }

    #[test]
    fn enabling_guard_does_not_report_cancellation() {
        let mut guard = CopyGuard::default();
        guard.set_enabled(false);

        assert!(!guard.set_enabled(true));
        assert!(guard.is_enabled());
    }
}

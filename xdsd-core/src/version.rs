//! 版本号的生成与表示。
//!
//! 版本是**空间级微秒时间戳**：发布时取 `max(now_us, 上一版 + 1)`，
//! 既严格递增又能直接读作更新时间。`now` 由调用方注入，方便测时钟回拨。

/// 计算下一个版本号。
///
/// `current` 是该空间当前已用的版本（从未发布过时为 0）。
/// 时钟回拨时 `current + 1` 胜出，保证严格递增。
pub fn next(current: i64, now_us: i64) -> i64 {
    let bumped = current.saturating_add(1);
    now_us.max(bumped)
}

/// 版本号的对外表示：十进制微秒字符串，直接用做 xDS 的 `version_info`。
pub fn version_info(version: i64) -> String {
    version.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advances_to_now_when_clock_moves_forward() {
        assert_eq!(
            next(1_700_000_000_000_000, 1_700_000_005_000_000),
            1_700_000_005_000_000
        );
    }

    #[test]
    fn stays_above_previous_when_clock_rolls_back() {
        let current = 1_700_000_000_000_000;
        // 时钟往回拨 60 秒
        let now = current - 60_000_000;
        assert_eq!(next(current, now), current + 1);
    }

    #[test]
    fn strictly_increasing_across_many_rollbacks() {
        let mut version = 0;
        let mut now = 1_700_000_000_000_000;
        for step in 0..1_000 {
            let previous = version;
            // 每 3 步回拨一次
            if step % 3 == 0 {
                now -= 1_000_000;
            } else {
                now += 1;
            }
            version = next(version, now);
            assert!(version > previous, "step {step}: {version} <= {previous}");
        }
    }

    #[test]
    fn first_release_uses_now() {
        assert_eq!(next(0, 1_700_000_000_000_000), 1_700_000_000_000_000);
    }

    #[test]
    fn survives_saturation_at_max() {
        assert_eq!(next(i64::MAX, 0), i64::MAX);
    }

    #[test]
    fn version_info_is_decimal_microseconds() {
        assert_eq!(version_info(1_700_000_000_123_456), "1700000000123456");
        assert_eq!(version_info(0), "0");
    }
}

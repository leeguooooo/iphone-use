//! Opt-in guard for raw agent coordinate taps, not a payment detector guarantee.
use crate::runner::ElementRow;

pub fn enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("IPHONE_USE_CHECKOUT_TAP_GUARD").is_ok_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
    })
}

pub fn has_checkout_cues(rows: &[ElementRow]) -> bool {
    let mut currency = false;
    let mut period = false;
    for row in rows {
        if row.visible == Some(false)
            || !row.rect.iter().all(|n| n.is_finite())
            || row.rect[2] <= 0.0
            || row.rect[3] <= 0.0
        {
            continue;
        }
        let label: String = row
            .label
            .chars()
            .take(512)
            .collect::<String>()
            .to_lowercase();
        let words: Vec<_> = label
            .split(|c: char| !c.is_alphabetic())
            .filter(|word| !word.is_empty())
            .collect();
        let control = matches!(row.kind.as_str(), "Button" | "Link" | "Cell" | "MenuItem");
        if (control
            && words.iter().any(|word| {
                matches!(
                    *word,
                    "subscribe" | "subscription" | "pay" | "buy" | "checkout" | "purchase"
                )
            }))
            || matches!(
                label.trim(),
                "subscribe" | "pay" | "buy" | "checkout" | "payment sheet" | "confirm purchase"
            )
            || (control
                && [
                    "订阅",
                    "訂閱",
                    "支付",
                    "付款",
                    "购买",
                    "購買",
                    "購入",
                    "購読",
                    "お支払い",
                ]
                .iter()
                .any(|cue| label.contains(cue)))
        {
            return true;
        }
        currency |= label
            .chars()
            .any(|c| matches!(c, '$' | '€' | '£' | '¥' | '￥'))
            || words
                .iter()
                .any(|word| matches!(*word, "usd" | "cny" | "jpy" | "eur"));
        period |= [
            "/month",
            "/mo",
            "per month",
            "/year",
            "/yr",
            "per year",
            "/week",
            "per week",
            "每月",
            "每年",
            "每周",
            "月額",
            "年額",
        ]
        .iter()
        .any(|cue| label.contains(cue));
    }
    currency && period
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(kind: &str, label: &str) -> ElementRow {
        ElementRow {
            kind: kind.into(),
            label: label.into(),
            rect: [0.0, 0.0, 100.0, 30.0],
            ..Default::default()
        }
    }
    #[test]
    fn visible_controls_and_split_subscription_prices_are_cues() {
        for label in [
            "Subscribe now",
            "Buy for $9.99",
            "Apple Pay",
            "立即购买",
            "購入する",
        ] {
            assert!(has_checkout_cues(&[row("Button", label)]), "{label}");
        }
        assert!(has_checkout_cues(&[
            row("StaticText", "$9.99"),
            row("StaticText", "/month")
        ]));
        assert!(!has_checkout_cues(&[
            row("Button", "Play"),
            row("StaticText", "How to buy apples")
        ]));
        let mut hidden = row("Button", "Subscribe");
        hidden.visible = Some(false);
        assert!(!has_checkout_cues(&[hidden]));
        let mut empty = row("Button", "Pay");
        empty.rect[2] = 0.0;
        assert!(!has_checkout_cues(&[empty]));
    }
}

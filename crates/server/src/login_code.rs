//! Deterministic OTP field identification. No values leave this module's callers.
use crate::runner::ElementRow;
fn text(row: &ElementRow) -> String {
    let raw = format!(
        "{} {} {}",
        row.label,
        row.placeholder.as_deref().unwrap_or(""),
        row.identifier.as_deref().unwrap_or("")
    );
    let chars: Vec<_> = raw.chars().collect();
    let mut spaced = String::new();
    for (index, &character) in chars.iter().enumerate() {
        if character.is_ascii_uppercase()
            && index > 0
            && (chars[index - 1].is_ascii_lowercase()
                || chars[index - 1].is_ascii_digit()
                || (chars[index - 1].is_ascii_uppercase()
                    && chars
                        .get(index + 1)
                        .is_some_and(|next| next.is_ascii_lowercase())))
        {
            spaced.push(' ');
        }
        spaced.push(character);
    }
    spaced.to_lowercase().replace(['_', '-'], " ")
}

fn usable(row: &ElementRow) -> bool {
    row.visible != Some(false)
        && row.enabled != Some(false)
        && row.rect.iter().all(|v| v.is_finite())
        && row.rect[2] > 0.0
        && row.rect[3] > 0.0
}
fn words<'a>(value: &'a str) -> impl Iterator<Item = &'a str> {
    value
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}
pub(crate) fn password_like(row: &ElementRow) -> bool {
    let value = text(row);
    if value.contains("one time password") || value.contains("one time passcode") {
        return false;
    }
    ["password", "passcode", "密码", "密碼", "パスワード"]
        .iter()
        .any(|word| value.contains(word))
}
fn code_word(value: &str) -> bool {
    words(value).any(|word| {
        matches!(
            word,
            "code" | "otp" | "otpcode" | "2fa" | "verificationcode"
        )
    })
}
fn negative(value: &str) -> bool {
    [
        "captcha",
        "promo",
        "coupon",
        "postal",
        "zip code",
        "referral",
        "invitation",
        "邀请码",
        "优惠码",
        "折扣码",
        "图形验证码",
        "画像認証",
    ]
    .iter()
    .any(|word| value.contains(word))
}
fn strong(value: &str) -> bool {
    code_word(value)
        && words(value).any(|word| matches!(word, "otp" | "otpcode" | "2fa" | "verificationcode"))
        || [
            "verification",
            "one time",
            "two factor",
            "authenticator",
            "security code",
            "sms code",
            "email code",
            "验证码",
            "校验码",
            "动态码",
            "認証コード",
            "認証番号",
            "ワンタイム",
            "コード",
        ]
        .iter()
        .any(|word| value.contains(word))
}
pub(crate) fn account_eligible(row: &ElementRow) -> bool {
    let value = text(row);
    let account = crate::login::ACCOUNT_HINTS
        .iter()
        .any(|hint| value.contains(&hint.replace(['_', '-'], " ")))
        || words(&value).any(|word| word == "id");
    let explicit_code = code_word(&value)
        || [
            "verificationcode",
            "验证码",
            "校验码",
            "动态码",
            "認証コード",
            "ワンタイム",
        ]
        .iter()
        .any(|word| value.contains(word));
    !password_like(row)
        && !negative(&value)
        && (account
            || !["search", "検索", "搜索"]
                .iter()
                .any(|word| value.contains(word)))
        && !explicit_code
        && (!strong(&value) || account)
}

fn short_box(row: &ElementRow) -> bool {
    let [_, _, w, h] = row.rect;
    (16.0..=100.0).contains(&w)
        && (16.0..=100.0).contains(&h)
        && w <= h * 1.6
        && !row.value_unavailable
        && row.value_truncated != Some(true)
        && row.value.as_deref().is_none_or(|value| {
            value.is_empty()
                || Some(value) == row.placeholder.as_deref()
                || (value.len() == 1 && value.as_bytes()[0].is_ascii_digit())
        })
}
pub(crate) fn context(rows: &[ElementRow]) -> bool {
    !rows
        .iter()
        .any(|row| row.kind == "SecureTextField" && usable(row))
        && rows
            .iter()
            .filter(|row| row.visible != Some(false) && row.kind != "Application")
            .any(|row| strong(&text(row)))
}
/// One ordinary OTP field, or one unambiguous horizontal row of 4..8 boxes.
/// AX order must run monotonically across that row (either LTR or RTL).
pub(crate) fn fields(rows: &[ElementRow]) -> Vec<usize> {
    if rows
        .iter()
        .any(|row| row.kind == "SecureTextField" && usable(row))
    {
        return vec![];
    }
    let context = rows
        .iter()
        .filter(|row| row.visible != Some(false) && row.kind != "Application")
        .map(text)
        .collect::<Vec<_>>()
        .join(" ");
    if negative(&context)
        && ["captcha", "图形验证码", "画像認証"]
            .iter()
            .any(|word| context.contains(word))
    {
        return vec![];
    }
    let context = strong(&context)
        || rows
            .iter()
            .filter(|row| {
                row.kind == "TextField"
                    && usable(row)
                    && short_box(row)
                    && !negative(&text(row))
                    && code_word(&text(row))
            })
            .count()
            >= 4;
    let fields: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.kind == "TextField" && usable(row) && !password_like(row) && !negative(&text(row))
        })
        .map(|(index, _)| index)
        .collect();
    if context {
        let boxes: Vec<usize> = fields
            .iter()
            .copied()
            .filter(|&index| {
                short_box(&rows[index])
                    && !(account_eligible(&rows[index])
                        && ["email", "username", "phone", "メール", "账号", "邮箱"]
                            .iter()
                            .any(|word| text(&rows[index]).contains(word)))
            })
            .collect();
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for index in boxes {
            if let Some(group) = groups.iter_mut().find(|group| {
                let first = &rows[group[0]];
                let row = &rows[index];
                row.depth == first.depth
                    && (row.rect[1] + row.rect[3] / 2.0 - first.rect[1] - first.rect[3] / 2.0).abs()
                        <= first.rect[3] * 0.25
                    && (row.rect[2] / first.rect[2] - 1.0).abs() <= 0.3
                    && (row.rect[3] / first.rect[3] - 1.0).abs() <= 0.3
            }) {
                group.push(index);
            } else {
                groups.push(vec![index]);
            }
        }
        let groups: Vec<_> = groups
            .into_iter()
            .filter(|group| {
                if !(4..=8).contains(&group.len()) {
                    return false;
                }
                let direction = (rows[group[1]].rect[0] - rows[group[0]].rect[0]).signum();
                direction != 0.0
                    && group.windows(2).all(|pair| {
                        let (a, b) = (&rows[pair[0]], &rows[pair[1]]);
                        let delta = (b.rect[0] - a.rect[0]) * direction;
                        delta >= a.rect[2] * 0.8 && delta <= a.rect[2] * 2.5
                    })
            })
            .collect();
        match groups.as_slice() {
            [one] => {
                if fields.iter().any(|index| {
                    !one.contains(index)
                        && !account_eligible(&rows[*index])
                        && (strong(&text(&rows[*index])) || code_word(&text(&rows[*index])))
                }) {
                    return vec![];
                }
                return one.clone();
            }
            [] => {}
            _ => return vec![],
        }
    }
    let exact: Vec<_> = fields
        .into_iter()
        .filter(|&index| {
            let value = text(&rows[index]);
            !account_eligible(&rows[index]) && (strong(&value) || (context && code_word(&value)))
        })
        .collect();
    if exact.len() == 1 {
        exact
    } else {
        vec![]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn row(kind: &str, label: &str, x: f64, y: f64) -> ElementRow {
        ElementRow {
            kind: kind.into(),
            label: label.into(),
            rect: [x, y, 36.0, 44.0],
            depth: 1,
            ..Default::default()
        }
    }
    #[test]
    fn camel_case_otp_identifiers_and_localized_accounts_keep_their_roles() {
        for identifier in ["userOtpCode", "otpDigitInput", "verificationCode"] {
            let mut field = row("TextField", "", 20.0, 100.0);
            field.identifier = Some(identifier.into());
            assert_eq!(fields(&[field]), vec![0], "{identifier}");
        }
        let mut field = row("TextField", "Search", 20.0, 100.0);
        for hint in ["E-mail verification", "ユーザー名", "手机号/邮箱"] {
            field.placeholder = Some(hint.into());
            assert!(account_eligible(&field), "{hint}");
        }
        field.label = "passwordCode".into();
        field.placeholder = None;
        assert!(fields(&[field]).is_empty());
    }

    #[test]
    fn otp_rows_are_unambiguous_and_keep_ax_order_in_both_directions() {
        for rtl in [false, true] {
            let mut rows = vec![row("StaticText", "Enter the verification code", 0.0, 50.0)];
            rows.extend((0..6).map(|index| {
                row(
                    "TextField",
                    "",
                    if rtl {
                        260.0 - index as f64 * 40.0
                    } else {
                        20.0 + index as f64 * 40.0
                    },
                    100.0,
                )
            }));
            assert_eq!(fields(&rows), vec![1, 2, 3, 4, 5, 6]);
            rows.extend(
                (0..6).map(|index| row("TextField", "", 20.0 + index as f64 * 40.0, 180.0)),
            );
            assert!(
                fields(&rows).is_empty(),
                "two code rows must not choose one"
            );
        }
    }
    #[test]
    fn password_code_identifiers_and_non_otp_fields_are_not_code_or_account_guesses() {
        for label in [
            "Password code",
            "passcode",
            "postal code",
            "Promo code",
            "Search",
        ] {
            let rows = vec![row("TextField", label, 20.0, 100.0)];
            assert!(fields(&rows).is_empty(), "{label}");
            assert!(!account_eligible(&rows[0]), "{label}");
        }
        let rows = vec![
            row("SecureTextField", "Password", 20.0, 100.0),
            row("TextField", "Verification code", 20.0, 160.0),
        ];
        assert!(
            fields(&rows).is_empty(),
            "a usable password page is not a code-only challenge"
        );
        let mut brand = vec![row("Application", "OTP Bank", 0.0, 0.0)];
        brand.extend((0..6).map(|index| row("TextField", "", 20.0 + index as f64 * 40.0, 100.0)));
        assert!(
            fields(&brand).is_empty(),
            "app branding alone is not an OTP prompt"
        );
        let rows = vec![row("TextField", "Verification email", 20.0, 100.0)];
        assert!(fields(&rows).is_empty());
        assert!(account_eligible(&rows[0]));
        for label in [
            "Verification code",
            "SMS code",
            "One-time password",
            "验证码",
            "認証コード",
        ] {
            let rows = vec![row("TextField", label, 20.0, 100.0)];
            assert_eq!(fields(&rows), vec![0], "{label}");
        }
    }
}

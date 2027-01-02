use crate::config::AppConfig;
use axum::http::HeaderMap;
use std::net::IpAddr;
use subtle::ConstantTimeEq;

pub(crate) const CAPTCHA_HEADER: &str = "x-amzn-waf-faucet-captcha";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptchaError {
    Invalid,
    Unavailable,
}

/// WAF validates the browser token. Only accept its success marker from a
/// trusted peer with a client IP chain already validated by the IP limiter.
/// Never accept the browser token, a cookie or a JSON field as evidence.
pub(super) fn verify_captcha(
    peer: IpAddr,
    headers: &mut HeaderMap,
    config: &AppConfig,
) -> Result<(), CaptchaError> {
    let repeated = headers.get_all(CAPTCHA_HEADER).iter().nth(1).is_some();
    let marker = headers.remove(CAPTCHA_HEADER);
    let expected = config
        .waf_captcha_secret
        .as_ref()
        .ok_or(CaptchaError::Unavailable)?
        .expose();
    if config.trusted_proxy_ips.is_empty()
        || expected.len() != 64
        || !expected
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(CaptchaError::Unavailable);
    }
    if repeated
        || !headers.contains_key("x-forwarded-for")
        || !config.trusted_proxy_ips.contains(&peer.to_canonical())
    {
        return Err(CaptchaError::Invalid);
    }
    let marker = marker.ok_or(CaptchaError::Invalid)?;
    if bool::from(marker.as_bytes().ct_eq(expected.as_bytes())) {
        Ok(())
    } else {
        Err(CaptchaError::Invalid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Secret;
    use axum::http::HeaderValue;

    #[test]
    fn only_a_single_matching_marker_from_a_trusted_peer_is_accepted() {
        let trusted = "127.0.0.1".parse().unwrap();
        let other = "192.0.2.1".parse().unwrap();
        let proof = "ab".repeat(32);
        let mut config = AppConfig::from_env().unwrap();
        config.trusted_proxy_ips = vec![trusted];
        config.waf_captcha_secret = Some(Secret::new(proof.clone()));
        assert!(!format!("{config:?}").contains(&proof));
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.2"));
        headers.insert("x-aws-waf-token", HeaderValue::from_static("browser-token"));
        headers.insert(
            "cookie",
            HeaderValue::from_static("aws-waf-token=browser-token"),
        );
        let invalid = Err(CaptchaError::Invalid);
        assert_eq!(verify_captcha(trusted, &mut headers, &config), invalid);
        for value in [String::new(), "cd".repeat(32), format!("{proof},{proof}")] {
            headers.insert(CAPTCHA_HEADER, HeaderValue::from_str(&value).unwrap());
            assert_eq!(verify_captcha(trusted, &mut headers, &config), invalid);
        }
        let value = HeaderValue::from_str(&proof).unwrap();
        headers.append(CAPTCHA_HEADER, value.clone());
        headers.append(CAPTCHA_HEADER, value.clone());
        assert_eq!(verify_captcha(trusted, &mut headers, &config), invalid);
        assert!(!headers.contains_key(CAPTCHA_HEADER));

        headers.insert(CAPTCHA_HEADER, value.clone());
        assert_eq!(verify_captcha(other, &mut headers, &config), invalid);
        headers.insert(CAPTCHA_HEADER, value.clone());
        let mapped = "::ffff:127.0.0.1".parse().unwrap();
        assert_eq!(verify_captcha(mapped, &mut headers, &config), Ok(()));
        assert!(!headers.contains_key(CAPTCHA_HEADER));
        headers.remove("x-forwarded-for");
        headers.insert(CAPTCHA_HEADER, value);
        assert_eq!(verify_captcha(trusted, &mut headers, &config), invalid);
    }

    #[test]
    fn incomplete_configuration_disables_claims() {
        let peer = "127.0.0.1".parse().unwrap();
        let mut config = AppConfig::from_env().unwrap();
        config.trusted_proxy_ips = vec![peer];
        let mut headers = HeaderMap::new();
        headers.insert("x-forwarded-for", HeaderValue::from_static("192.0.2.2"));
        for value in [String::new(), "ab".repeat(31), "xy".repeat(32)] {
            config.waf_captcha_secret = Some(Secret::new(value.clone()));
            headers.insert(CAPTCHA_HEADER, HeaderValue::from_str(&value).unwrap());
            assert_eq!(
                verify_captcha(peer, &mut headers, &config),
                Err(CaptchaError::Unavailable)
            );
        }
        config.waf_captcha_secret = Some(Secret::new("ab".repeat(32)));
        config.trusted_proxy_ips.clear();
        assert_eq!(
            verify_captcha(peer, &mut headers, &config),
            Err(CaptchaError::Unavailable)
        );
    }
}

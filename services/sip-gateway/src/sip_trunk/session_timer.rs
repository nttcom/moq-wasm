use std::time::Duration;

use rsipstack::sip::{Header, Headers};

/// The gateway's `Min-SE`: the shortest interval RFC 4028 §4 allows.
const MIN_INTERVAL_SECS: u32 = 90;
/// The interval the gateway's INVITE asks for (RFC 4028 §4 recommends 1800 s).
const OFFERED_INTERVAL_SECS: u32 = 1800;
/// The refresher's peer sends BYE this long before the session would expire,
/// at most (RFC 4028 §10).
const BYE_MARGIN_SECS: u32 = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refresher {
    Gateway,
    Trunk,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionTimer {
    interval_secs: u32,
    pub(crate) refresher: Refresher,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InviteTimer {
    None,
    TooShort,
    Accepted(SessionTimer),
}

pub(crate) fn invite_headers() -> Vec<Header> {
    vec![
        Header::Supported("timer".into()),
        Header::SessionExpires(OFFERED_INTERVAL_SECS.to_string().into()),
        min_se(),
    ]
}

pub(crate) fn min_se() -> Header {
    Header::Other("Min-SE".to_string(), MIN_INTERVAL_SECS.to_string())
}

impl SessionTimer {
    pub(crate) fn from_answer(headers: &Headers) -> Option<Self> {
        let (interval_secs, refresher) = session_expires(headers)?;
        Some(Self {
            interval_secs,
            refresher: match refresher {
                Some(Role::Uas) => Refresher::Trunk,
                Some(Role::Uac) | None => Refresher::Gateway,
            },
        })
    }

    pub(crate) fn for_invite(headers: &Headers) -> InviteTimer {
        let supports_timer = supports_timer(headers);
        let Some((interval_secs, refresher)) = session_expires(headers) else {
            return InviteTimer::None;
        };
        if interval_secs < MIN_INTERVAL_SECS {
            return InviteTimer::TooShort;
        }
        InviteTimer::Accepted(Self {
            interval_secs,
            refresher: match refresher {
                Some(Role::Uas) => Refresher::Gateway,
                Some(Role::Uac) => Refresher::Trunk,
                None if supports_timer => Refresher::Trunk,
                None => Refresher::Gateway,
            },
        })
    }

    /// `Session-Expires` with the refresher, named as the `uac` or `uas` of
    /// the request it travels in or answers (RFC 4028 §7.4):
    /// `gateway_sends_request` for the gateway's own refresh.
    pub(crate) fn session_expires(&self, gateway_sends_request: bool) -> Header {
        let refresher = if (self.refresher == Refresher::Gateway) == gateway_sends_request {
            "uac"
        } else {
            "uas"
        };
        Header::SessionExpires(format!("{};refresher={refresher}", self.interval_secs).into())
    }

    pub(crate) fn wait(&self) -> Duration {
        let secs = match self.refresher {
            Refresher::Gateway => self.interval_secs / 2,
            Refresher::Trunk => self.interval_secs - BYE_MARGIN_SECS.min(self.interval_secs / 3),
        };
        Duration::from_secs(secs.into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Uac,
    Uas,
}

/// Whether `Supported` lists the `timer` option tag (RFC 4028 §9): option
/// tags are comma-separated across any number of header lines, `k` is the
/// compact form, and tags are compared without case.
fn supports_timer(headers: &Headers) -> bool {
    let lists_timer = |value: &str| {
        value
            .split(',')
            .any(|tag| tag.trim().eq_ignore_ascii_case("timer"))
    };
    headers.iter().any(|header| match header {
        Header::Supported(value) => lists_timer(value.value()),
        Header::Other(name, value) if name.eq_ignore_ascii_case("k") => lists_timer(value),
        _ => false,
    })
}

/// The delta-seconds and the `refresher` of `Session-Expires`
/// (`1800;refresher=uac`), or of its compact form `x`.
fn session_expires(headers: &Headers) -> Option<(u32, Option<Role>)> {
    let value = headers.iter().find_map(|header| match header {
        Header::SessionExpires(value) => Some(value.value().to_string()),
        Header::Other(name, value) if name.eq_ignore_ascii_case("x") => Some(value.clone()),
        _ => None,
    })?;
    let mut parts = value.split(';');
    let interval_secs = parts.next()?.trim().parse().ok()?;
    let refresher = parts.find_map(|param| {
        let (name, value) = param.split_once('=')?;
        if !name.trim().eq_ignore_ascii_case("refresher") {
            return None;
        }
        match value.trim().to_ascii_lowercase().as_str() {
            "uac" => Some(Role::Uac),
            "uas" => Some(Role::Uas),
            _ => None,
        }
    });
    Some((interval_secs, refresher))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(session_expires: &str) -> Headers {
        vec![Header::SessionExpires(session_expires.into())].into()
    }

    fn invite_with(supported: &[Header], session_expires: &str) -> Headers {
        let mut headers = Headers::default();
        for header in supported {
            headers.push(header.clone());
        }
        headers.push(Header::SessionExpires(session_expires.into()));
        headers
    }

    #[test]
    fn table2_chooses_the_refresher_from_supported_and_the_request_refresher() {
        // Arrange: (UAC supports timer, refresher in request, expected gateway refresher).
        // Rows with explicit refresher and no Supported are NA in Table 2; the
        // gateway keeps honoring the explicit refresher.
        let cases: &[(bool, Option<&str>, Refresher)] = &[
            (false, None, Refresher::Gateway),
            (false, Some("uac"), Refresher::Trunk),
            (false, Some("uas"), Refresher::Gateway),
            (true, None, Refresher::Trunk),
            (true, Some("uac"), Refresher::Trunk),
            (true, Some("uas"), Refresher::Gateway),
        ];
        for &(supports_timer, requested_refresher, expected) in cases {
            let supported = if supports_timer {
                vec![Header::Supported("timer".into())]
            } else {
                Vec::new()
            };
            let session_expires = match requested_refresher {
                Some(refresher) => format!("600;refresher={refresher}"),
                None => "600".to_string(),
            };
            let headers = invite_with(&supported, &session_expires);

            // Act
            let InviteTimer::Accepted(timer) = SessionTimer::for_invite(&headers) else {
                panic!("a 600 s timer is accepted");
            };

            // Assert: the 200 OK Session-Expires and the gateway's refresh headers and timing.
            assert_eq!(
                timer.refresher, expected,
                "supported={supports_timer} refresher={requested_refresher:?}"
            );
            let (answer_refresher, refresh_refresher, wait) = match expected {
                Refresher::Gateway => ("uas", "uac", Duration::from_secs(300)),
                Refresher::Trunk => ("uac", "uas", Duration::from_secs(568)),
            };
            assert_eq!(
                timer.session_expires(false).value(),
                format!("600;refresher={answer_refresher}")
            );
            assert_eq!(
                timer.session_expires(true).value(),
                format!("600;refresher={refresh_refresher}")
            );
            assert_eq!(timer.wait(), wait);
        }
    }

    #[test]
    fn supported_timer_is_read_from_all_option_list_forms() {
        // Arrange: (description, Supported headers, gateway refreshes without an explicit refresher)
        let cases: &[(&str, &[Header], bool)] = &[
            ("absent", &[], true),
            ("single tag", &[Header::Supported("timer".into())], false),
            (
                "comma-separated list",
                &[Header::Supported("100rel, timer, replaces".into())],
                false,
            ),
            (
                "several header lines",
                &[
                    Header::Supported("100rel".into()),
                    Header::Supported("timer".into()),
                ],
                false,
            ),
            (
                "compact k header",
                &[Header::Other("k".into(), "100rel, timer".into())],
                false,
            ),
            (
                "case-insensitive tag",
                &[Header::Supported("TiMeR".into())],
                false,
            ),
            (
                "only a substring",
                &[Header::Supported("pretimer, timerfoo".into())],
                true,
            ),
        ];
        for (description, supported, gateway_refreshes) in cases {
            let headers = invite_with(supported, "600");

            // Act
            let InviteTimer::Accepted(timer) = SessionTimer::for_invite(&headers) else {
                panic!("a 600 s timer is accepted");
            };

            // Assert
            assert_eq!(
                timer.refresher == Refresher::Gateway,
                *gateway_refreshes,
                "{description}"
            );
            assert_eq!(
                timer.session_expires(false).value(),
                if *gateway_refreshes {
                    "600;refresher=uas"
                } else {
                    "600;refresher=uac"
                },
                "{description}"
            );
        }
    }

    #[test]
    fn the_refresher_is_named_from_the_side_of_each_request() {
        // Act / Assert
        let timer = SessionTimer::from_answer(&headers("90;refresher=uas")).unwrap();
        assert_eq!(
            (timer.interval_secs, timer.refresher),
            (90, Refresher::Trunk)
        );
        assert_eq!(timer.session_expires(false).value(), "90;refresher=uac");
        let timer = SessionTimer::from_answer(&headers("1800")).unwrap();
        assert_eq!(timer.refresher, Refresher::Gateway);
        assert_eq!(timer.session_expires(true).value(), "1800;refresher=uac");
        assert_eq!(SessionTimer::from_answer(&Headers::default()), None);
    }

    #[test]
    fn a_trunk_s_invite_refreshes_itself_unless_it_asks_the_gateway() {
        // Act / Assert
        let InviteTimer::Accepted(timer) =
            SessionTimer::for_invite(&invite_with(&[Header::Supported("timer".into())], "600"))
        else {
            panic!("a 600 s timer is accepted");
        };
        assert_eq!(timer.refresher, Refresher::Trunk);
        assert_eq!(timer.session_expires(false).value(), "600;refresher=uac");
        let InviteTimer::Accepted(timer) =
            SessionTimer::for_invite(&headers("600 ; Refresher = UAS"))
        else {
            panic!("a 600 s timer is accepted");
        };
        assert_eq!(timer.refresher, Refresher::Gateway);
        assert_eq!(timer.session_expires(false).value(), "600;refresher=uas");
        assert_eq!(timer.session_expires(true).value(), "600;refresher=uac");
        assert_eq!(
            SessionTimer::for_invite(&headers("60")),
            InviteTimer::TooShort
        );
        assert_eq!(
            SessionTimer::for_invite(&Headers::default()),
            InviteTimer::None
        );
        assert_eq!(
            SessionTimer::for_invite(&headers("soon")),
            InviteTimer::None
        );
    }

    #[test]
    fn the_refresher_acts_at_half_the_interval_and_the_other_side_just_before_it_expires() {
        // Arrange
        let timer = |interval_secs, refresher| SessionTimer {
            interval_secs,
            refresher,
        };

        // Act / Assert
        assert_eq!(
            timer(90, Refresher::Gateway).wait(),
            Duration::from_secs(45)
        );
        assert_eq!(timer(90, Refresher::Trunk).wait(), Duration::from_secs(60));
        assert_eq!(
            timer(1800, Refresher::Trunk).wait(),
            Duration::from_secs(1768)
        );
    }
}

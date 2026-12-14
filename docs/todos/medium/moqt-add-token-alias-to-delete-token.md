# [S] Add `token_alias` to `AuthorizationToken::Delete`

Next: change `AuthorizationToken::Delete` in `crates/moqt/src/modules/moqt/control_plane/control_messages/messages/parameters/authorization_token.rs:23` to `Delete { token_alias: u64 }`, update its draft-14 `decode`/`encode` (`:88`, `:133`) and draft-18 `decode_token`/`encode_token` (`crates/moqt/src/modules/moqt/version/draft18/parameters.rs:213-216,242`), and update the match in `services/relay/src/modules/auth/token_parameter.rs:29`.

## Goal

`AuthorizationToken::Delete` carries its `Token Alias` across both draft-14 (§9.2.1.1) and draft-18 (§10.2.2) codecs without failing or losing bytes.
Today `Delete` has no `token_alias` field, so draft-18 `encode_token` bails and `decode_token` discards the alias, while draft-14 `encode` omits the required alias on the wire and `decode` leaves it unread.

## Plan

Breaking for `moqt::AuthorizationToken` (`crates/moqt/src/lib.rs:16`); within the workspace only `services/relay/src/modules/auth/token_parameter.rs:29` matches `Delete`.

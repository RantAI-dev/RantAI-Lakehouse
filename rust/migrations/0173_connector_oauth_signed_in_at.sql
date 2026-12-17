-- SRC-63 (QA `SN-F2`): when the last sign-in of an OAuth connector was stored.
--
-- After "Sign in again" the connector page kept waiting for ten minutes, and
-- kept saying the provider refused the last run: the sign-in replaces the
-- sealed refresh token under the same managed reference, so no row changed and
-- nothing told the page that a new one had arrived.
--
-- # Who writes it
--
-- Only the sign-in callback (`routes/connector_oauth.rs`), after the refresh
-- token is stored, with the database's clock. A refresh token the provider
-- rotates during a run or a connection test does not move it: nobody signed in.
--
-- # Why nullable and additive
--
-- `NULL` is "no sign-in recorded": every connector that signed in before this
-- migration, and every connector that does not sign in this way.
ALTER TABLE connector
    ADD COLUMN oauth_signed_in_at TIMESTAMPTZ NULL;

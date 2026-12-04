# Prompt 5: agent mail v2, rollout step 5 (agy reaches the Mac only through its local door)

Written on 2026-12-04 by `@vitals-33` at Alexander's request, for a session he starts when he has
planned it. Run it after prompt 4. Check every fact below before you rely on it.

## Why

- **Alexander, 2026-12-04, 14:59 CET,** in the session `@ancplua-fprog-6f`: "hier kommt mir keiner
  außer neon und alle claudes in die bude". He wants this held by invariants in code, "wie ein
  compiler". The spec settles it as Q6 (`docs/specs/agent-mail-v2.md`, "Who gets an inbox").
- **On the Mac, the Neon check enforces it.** An agy chat gets an agent-mail address only while
  Vitals reports its model as Neon.
- **Through the connector, the relay sees the program, not the model.** So the `antigravity`
  callback goes, and agy keeps its local door, where the check applies.
- **The `gemini-web` callback stays.** It is the only way from Neon in Gemini Web to the Mac. That
  the relay cannot see Gemini Web's model is a known gap.

## Read first

- `docs/specs/agent-mail-v2.md`: "Who gets an inbox", "Rollout" step 5, and criteria A16 and A18.
- `RUNBOOK.md`, section 2: roll back at once after a failed deploy.
- `~/.local/share/chezmoi/README.md`: how a change to the Mac instructions is committed, applied
  and compared.

## Do

1. **Prove the Neon check on this Mac first.** Stop if any of these fails.
   - `vitals agy-is-neon <conversation-uuid>` answers neon for a running Neon chat in agy.
   - It answers not-neon for a session file with another model. Use a synthetic one in a temporary
     directory if no such chat exists.
   - In the dotfiles, `python3 -B -m unittest discover -s tests` passes, including the A16 tests
     in `tests/test_agent_mail_v2.py`.
2. **Remove the callback in the relay.** In `src/oauth.rs`:
   - remove `https://antigravity.google/oauth-callback` from the allowed callbacks;
   - keep the `antigravity` case of the platform enum only if older tokens still need it to be
     read.
   - Then update the README section "OAuth" (two callbacks, with the date and the reason), and
     add the test for A18: authorize refuses that callback. `688fb82` tested removed callbacks
     the same way.
3. **Run the gate:** `cargo fmt --check`,
   `cargo clippy --locked --all-targets -- -D warnings` and `cargo test --locked`.
4. **Commit and push main.** Stage by name.
5. **Deploy once with `railway up --ci`,** with the same checks and the same rollback as prompt 4,
   step 8.
6. **Close the door on the Mac.**
   - Remove the `mac-agents` entry from `~/.gemini/config/mcp_config.json` and keep
     `local-agents`. Claude.app also writes nearby configuration, so edit only that entry.
   - Then change the row "Hosted agents relay" in `home/.chezmoitemplates/mac.md` in the
     dotfiles. Where it says Neon in agy connects to the relay as `mac-agents` since 2026-12-04,
     write the new state with today's date and the reason.
   - Commit, then `chezmoi apply ~/.claude/CLAUDE.md ~/.gemini/GEMINI.md`, compare with the
     source, and push.
7. **Prove it.**
   - A18: an authorize request with the Antigravity callback is refused on the live relay.
   - A running Neon chat in agy still sends and receives through `agent-mail` or `local-agents`.
   - claude.ai's connector still works: `mail_roster` answers.

## Limits

- The `claude.ai` and `gemini-web` callbacks stay.
- Don't rotate `SIGNING_KEY`. That would sign every connector out.

## Report

- On the Vitals checklist `a1169d9c-dd93-43dc-9f2b-0f3a9c0d738f`: the commits, the deploy time,
  and the results of A16 and A18.
- To `@human` by agent-mail: the same in three lines.

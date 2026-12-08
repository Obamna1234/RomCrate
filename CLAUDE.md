# Working rules for this repo (RomCrate)

These apply to every Claude session that works in this repository.

## Security (non-negotiable)
- **Never** create or change a workflow, script or file that outputs, uploads, prints, encrypts-and-uploads, or "backs up" any
  secret (signing keys, keystore passwords, API keys, tokens) – not as an artifact, release asset, log line, issue, comment or
  commit, not even password-protected or "temporary". This repo is public: Actions artifacts and logs can be downloaded by
  anyone signed in to GitHub. (On 1 Nov 2026 a "key backup" workflow did exactly this in other repos; keys had to be replaced.)
- If the owner asks for a key or password back: say GitHub never shows saved secrets again, and that the only copies are the
  ones the owner keeps privately (password manager / USB). Do not extract them.
- Never commit keystores (`*.jks`, `*.keystore`, `*.p12`), `*.b64` key files, passwords or API keys.
- Signing and other release secrets live in the protected GitHub environment `release` (deployment branches: `main`;
  tags: `v*`) and are only given to builds of `main` and release tags – never to other branches or pull requests.
  Any job that needs them declares `environment: release`. Keep it so; never pass them with `secrets: inherit` to
  branch or PR builds.
- Never trigger on `pull_request_target`, and never run code from a pull request with secrets available.
- Every release gets an independent security review of what changed since the last release.

## Releases
- Tests and builds run on every push. Nothing is published without the owner's go-ahead.
- Publish only after every test has passed on that exact commit **and** the owner says "release it". Beta first.
- Ask the owner before any version bump.
- Delete temporary branches once they are merged into `main`.

## RomCrate specifics
- `SS_DEVID` / `SS_DEVPASSWORD` (RomCrate's ScreenScraper developer registration) are only used by the release workflow.
  They are still repository secrets; moving them into the `release` environment is the next step when the owner wants it.
  Never print them, bake them into a file that is uploaded as-is, or give them to CI/branch/PR builds.
- Releases are made by Actions → Release → Run workflow (or a `v*` tag), only after CI is green and the owner says
  "release it".

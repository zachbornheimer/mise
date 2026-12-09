# Dotfiles efficiency proof

Create one isolated fixture with the user's existing git identity, signing policy and pre-push hooks:

```sh
mise run test:dotfiles-fixture -- --binary /absolute/path/to/mise --age-keygen /absolute/path/to/age-keygen --archive /tmp/mise-realsize-fixture-3800-400-98.tgz
```

Run only after builds and fixture generation stop:

```sh
mise run test:dotfiles-holistic -- --binary /absolute/path/to/mise --archive /tmp/mise-realsize-fixture-3800-400-98.tgz --rounds 3 --concurrent-limit 5 --cold-limit 2 --output /absolute/path/to/proof.json
```

The proof refuses false success: ten independent edits must be saved before any repair capture; a second isolated home must adopt identical tracked bytes and executable modes; a deliberately rejected push must return nonzero and must not report zero pending publications; retry and fresh-process no-op sync must converge. The receiver fetches with `dot sync` before applying with `dot pull`, which intentionally does not fetch. Local checkpoints are compared with the actual bare remote ref, not only the status counter.

A first real publication warms hook dependencies and reports `first_publish_s` separately. Hooks are not disabled. The restore allowlists configuration, history and the local origin, excluding hook-installed tools, caches and absolute tracking symlinks. Cold timing deletes only the ancestry proof after warming the relocated fixture; authenticated per-object verdicts remain.

A run that fails a timing or correctness assertion is a failure, not a speed result. Local-origin timing excludes internet latency. Fleet rollout and real-origin latency need separate evidence. Use interleaved multi-round measurements for later per-branch necessity comparisons; do not compare absolute timings taken in different windows. Public proposal branches should omit this local integration harness unless upstream requests it.

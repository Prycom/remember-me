Rolling test builds for Linux x86_64 and Windows 10/11 x64.

- Round avatars crop non-square photos to a centered square before masking and stay circular at any window width or terminal cell aspect; the "как есть" mode remains unchanged.
- Settings rows and sections have icons for quicker scanning.
- Chat messages can be copied with `c`; text can be selected by mouse drag or `v` + arrows, and copied with `Ctrl+Shift+C`.
- Pasted text longer than 1200 bytes is saved as a private `.txt` file and sent through the existing consent-based transfer flow.
- Noise suppression gains 1–3 strength levels; 2–3 add an STFT spectral post-filter after RNNoise (+10 ms latency).
- Persistent event log in the state `logs/remember-me.log` with rotation, panic hook and `RM_LOG_LEVEL` / `RM_LOG_FILE` controls; `RM_DEBUG=1` still mirrors diagnostics to stderr.
- Regression coverage now includes Unicode/Wrap text selection, long-message file boundaries, spectral post-filter speech retention and logger rotation.

Update the clients with F5 and restart. No relay update is required for these changes.

Assets:

- `remember-me`: Linux x86_64 terminal client; system Opus and audio libraries required.
- `remember-me.exe`: portable Windows x64 client; bundled Opus and C runtime.
- `remember-me-server`: static Linux x86_64 relay; no audio libraries required.
- Platform-specific `.manifest.toml` / `.sha256`: update metadata and checksums.

# Validation scope

What is tested, and how far. It is not a claim that every hardware and desktop combination is supported.

## Automated CI

The public workflow builds and tests Linux and Windows on every change:

- **Engine**: opening, playing, seeking and ending generated files; HTTP streams with ranges; HLS on demand (MPEG-TS, and fragmented MP4 with its sound in a separate playlist made of byte ranges); live HLS with a sliding window and timestamp restarts; a web radio behind a PLS playlist, with reconnection; a simulated Chromecast (Cast v2 over TLS).
- **Sound effects**: normalization, compressor, stereo widening and replay gain are measured on generated tones; replay gain tags are read from ID3, Vorbis comment and UTF-16 samples.
- **Linux desktop**: isolated FileChooser protocol test, and headless Wayland and X11 scenarios with real pointer input (playback, seek, fullscreen, every settings page, themes, engine restart, Stop). A PulseAudio null sink stands for the sound card.

The software renderer used there does not test physical GPU acceleration. Passing CI does not establish parity between devices.

## Tests run by hand

- Real Internet streams (`cargo test -p ondrane --lib online -- --ignored`): FIP in MP3, AAC and live HLS; a 1080p60 H.264 HLS stream; Apple's fragmented MP4 example.
- Hardware decoding on Windows (`engine::mf` tests): needs a graphics card.

## Remaining limits

- HLS: encrypted streams, AC-3/E-AC-3, Opus and AV1 tracks, and separate sound in raw AAC segments are not supported. Ogg web radios are not supported either.
- Discs, cameras, screen capture, recording and conversion are not supported.
- Interlaced video is shown without deinterlacing.
- Zero-copy GPU video and HDR passthrough are not implemented. On Linux, video is decoded by the processor.
- Native Wayland drag-and-drop is limited by winit 0.30; optional XWayland mode provides a workaround.
- Casting has not been verified on a physical Chromecast.
- The Flatpak is an upstream GitHub bundle. It is not reviewed by Flathub.

Private local runtime files, personal configuration and desktop screenshots are excluded from the public source tree. Public screenshots show only generated media.

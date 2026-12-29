# Fixtures

Synthetic clips (FFmpeg test pattern and tone), so that the tests need neither
`mkvmerge` nor any encoder but those of the packaged FFmpeg.

- `compressed-tracks.mkv`: written by `mkvmerge`, whose zlib compression of
  subtitle tracks FFmpeg can read only when it is built with zlib. H.264, AAC,
  SRT and PGS both compressed, a font, a JPEG and a PNG cover.
- `variable-rate.mkv`: H.264 at 24 and then 120 frames a second, starting
  after nine seconds, with 64-bit PCM audio, which the packaged FFmpeg copies
  but cannot decode. 192 frames.
- `same-times.mkv`: H.264, 48 frames, some with the time of the one before.
- `mp4-extras.mp4`: H.264, AAC, `mov_text` subtitles, chapters, two equal
  timecode tracks and a JPEG cover: what MKV cannot take as it is.

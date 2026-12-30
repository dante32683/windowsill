# Recorded probes

These are actual `ffprobe` JSON outputs from FFmpeg 9.0.2 on a Windows laptop.
Only `format.filename` was reduced to a basename. Recreate them in a scratch
folder, using `-show_streams -show_format -show_chapters -of json`.

```powershell
ffmpeg -nostdin -hide_banner -loglevel error -f lavfi -i 'testsrc2=size=1920x1200:rate=12:duration=1' -f lavfi -i 'sine=frequency=440:duration=1' -map 0:v -map 1:a -c:v libx264 -preset ultrafast -crf 16 -c:a aac large.mp4
```

Probe `large.mp4` for `h264-aac.json`. Create `subtitles.srt` with this content:

```text
1
00:00:00,000 --> 00:00:00,800
Flip validation
```

Then generate and probe the incompatible-container sample for
`h264-flac-subtitle.json`:

```powershell
ffmpeg -nostdin -hide_banner -loglevel error -i large.mp4 -i subtitles.srt -map 0 -map 1 -c:v copy -c:a flac -c:s srt tracks.mkv
```

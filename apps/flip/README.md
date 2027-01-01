# Flip

Flip converts files from Explorer's right-click menu. Select one or more files, right-click, open **Flip**, and choose
a format. It converts images, audio, video, and text.

![Flip's menu in Explorer, with formats to convert a photo to](../../docs/images/flip.webp)

- If Flip replaced your file, **Undo conversion** brings the original back. If it made a copy, that removes the copy. It
  still works after you rename the converted file. If you edited the converted file, Flip keeps your edited version next to
  the original.
- **Remove location and camera info** works on JPEG, PNG, and WebP photos. The original, with its location, is kept so you
  can undo it.
- **Remove audio** works on MP4, MOV, MKV, and WebM videos. It saves a silent copy next to the original.
- Undo works for 30 days. The oldest originals are deleted sooner if they take up more than 5 GB on a drive, or if there
  are more than 2,000. If you blacked something out of a photo, its original is kept for about a day.
- Formats that lose something say so in the menu, like **GIF (no sound)**, and are saved as a new file next to the
  original.

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer. FFmpeg and libheif, which Flip uses, have
[their own licenses](../../README.md#license).

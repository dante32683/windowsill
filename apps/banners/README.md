# Banners

Banners shows your notifications as cards, grouped by app, instead of Windows' own banners.

![Two Banners cards, one for mail and one for a calendar](../../docs/images/banners.webp)

- Cards from the same app stack up, and you can expand the stack or dismiss it all at once.
- If a message has a one-time code in it, the card has a button that copies it.
- Cards wait while your pointer is over them. If you step away, they're held, and you get a summary when you come back.
- Right-click a card to mute that app for an hour. You can pause everything from the tray menu.

## Choose your apps

Banners doesn't show anything until you choose apps. Right-click its tray icon and choose **All apps**, or pick them under
**Apps shown by Banners**, which lists the apps that sent a notification recently.

For the apps you choose, Banners turns off Windows' own banner and sound. It puts those settings back the way they were
when it quits, when you sign out, and when you uninstall it. Everything still goes to Notification Center.

## Install

Use the [windowsill installer](../../README.md#install), or [build it from source](../../docs/install.md).

## License

Licensed under [MIT](../../LICENSE-MIT) or [Apache-2.0](../../LICENSE-APACHE), whichever you prefer.

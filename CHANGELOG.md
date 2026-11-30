# Changelog

User-facing changes in each release. Each release on GitHub lists these notes and its pull requests.

## Unreleased

### New

- Dock items animate as they appear, move and leave, and the notification flyout settles with a bounce when it opens. Window previews rise gently into place as they fade in. (#154, by @JulienMaille)

## 0.9.1 - 2026-11-30

### New

- Hovering an app in the dock shows a live preview of each of its windows, with its title and a close button. Previews are the new default **Window list**, also for configs still on the old default. To go back, choose **Titles, for multiple windows** in Settings. (#143, #150)

### Fixes

- Turning off **Launcher at the bottom** or **Show the dock** no longer leaves a still picture of the old dock at the bottom of the screen, which stayed there even while autohide hid the new dock. (#141)

### Thanks

@JulienMaille built the base for window previews in #136.

## 0.9.0 - 2026-11-25

### New

- `dock_margin` in the config, or **Gap below the dock** under Appearance › Advanced in Settings, sets the gap below the dock, from 0 to 24 DIP. At 0 the dock sits on the screen edge, and with the dock kept visible, maximized windows get the space back. (#126, by @SorbetMango, fixes #125)
- With autohide on, the dock can stay up until a window covers it: turn on **Hide only when windows overlap**. (#128, fixes #110)
- Touching the bottom edge brings up the dock over fullscreen apps, also with **Keep the dock visible** on. (#129, fixes #114)
- Now opens the Sound controls in place, under its volume slider. (#130, fixes #100)
- Apps can be pinned to the dock from the launcher without opening them: select one and press Tab. (#127, part of #109)
- Right-click a result, or press Tab, for more actions such as Pin to dock. The selected result shows Tab when it has more. (#127)
- Now is laid out like quick settings: tiles for Wi-Fi, Bluetooth, Night light, Dark mode, Mute and Power saver, what's playing, and volume with its output. Power saver is greyed out while plugged in. Lock, Sleep, Restart and Shut down sit along the bottom. (#132, #134, fixes #109)

### Changes

- Settings is built into Wisp: it opens faster, uses less memory, and Wisp is now a single `wisp.exe` of about 2.5 MB instead of two files of 12 MB. Run `wisp.exe --settings` to open it from a script. (#135, fixes #59)
- Updates from 0.8 install as usual and remove the old `wisp-settings.exe`. (#135)

### Fixes

- With autohide on, the dock stays up while the pointer rests on the bottom edge beside it, instead of hiding and coming back in a loop. (#139, fixes #138)

### Thanks

@SorbetMango added the gap below the dock in #126.

## 0.8.2 - 2026-11-20

### Fixes

- The arrow in the dock lists only the notification icons missing from the dock, instead of all of them again. (#104, by @JulienMaille, fixes #40, #53)
- The arrow in the dock hides when no notification icons are behind it, instead of opening an empty popup. (#120, fixes #113)
- Right-clicking a hidden tray icon keeps the hidden icons open beside its menu, until the menu closes or you click elsewhere. Before, they closed as the menu opened. (#116, by @dogancemd)
- Tray icons of apps that started before Wisp, such as the Epic Games Launcher, answer clicks and right-clicks, and tray icons flicker less while Wisp starts. (#116, by @dogancemd)
- On a wired connection, including USB tethering, the dock shows Ethernet instead of Wi-Fi as disconnected. (#121, fixes #119)
- Windows Settings pages use your Windows language in launcher results and search. English names still work. (#118, fixes #117)

### Thanks

@JulienMaille and @dogancemd came back with #104 and #116.

## 0.8.1 - 2026-11-17

### Fixes

- Files and folders from search open on Windows in languages other than English, such as German or French. Before, they failed with a file-not-found error. (#103, fixes #101)

## 0.8.0 - 2026-11-16

### New

- Right-click an app in the dock for its Jump List: its recent files and its own tasks, as on the taskbar. (#90, fixes #74)
- Choose a color for the dock and the launcher in Settings, under Appearance > Advanced. Turn on Custom dock color, then pick a preset, set hue, saturation, lightness and alpha, or type a hex value or red, green and blue numbers. Text turns light or dark to stay readable, and with Acrylic the color's alpha sets how much of the theme's acrylic shows through. Turning the switch off returns to the theme's colors. (#72, by @Kendoismebutmaybenot, fixes #60)
- Open or close the launcher by tapping the Windows key alone. Turn on Use Win key in Settings, under Launcher; it replaces your shortcut, and Windows shortcuts such as Win+E still work. (#80)
- Turn Night Light on or off and switch Windows between dark and light mode from the launcher: type `night light`, or `theme`, `dark` or `light` for one toggle. Minimize, maximize, restore, close or keep on top the window you opened the launcher over. (#76, #78, fixes #62)
- File search also finds words inside file names, such as `report` in `bug-reporting.txt`. When [Everything](https://www.voidtools.com/) is running, Wisp asks it instead of the Windows index, so it also finds files on other drives and in folders the index skips; turn this off in Settings, under Files. (#57, by @RayTrunk, fixes #56)
- Wisp checks daily for stable updates and shows a notification once per version, with an update row in the launcher. Turn checks off in Settings. Metered connections and Nightly builds skip checks. (#77, fixes #43)
- When an update is available, the launcher shows a What's new row under it, opening the release notes, and the update notification opens Settings, where What's new sits beside Update. (#97, fixes #94)
- A dock app's right-click menu shows an arrow beside its name, opening New window, Run as administrator, Open file location and Properties. Pin to dock or Unpin from dock stays in the main menu. Close window or Close all windows shows when the app has windows, and End task shows when it is turned on for the taskbar in Windows Settings (System > For developers). Items that don't apply are hidden. (#73, by @Kendoismebutmaybenot)
- Hide the search button in the dock: turn off Search button in Settings, under Dock, or set `dock_search_button = false`. Your shortcut still opens the launcher. (#81, #82, by @SorbetMango, fixes #79)
- Find Windows tools by their program name, such as `cmd`, `taskmgr` or `regedit`, whatever the language of Windows. (#89, fixes #84)
- Type `wisp` or `settings` in the launcher to open Wisp's Settings, also while the taskbar and its tray icon are hidden. (#86)
- Hibernate from the launcher when the PC supports hibernation and has a hibernation file. (#87, fixes #83)
- Choose which screen the dock shows on, under Dock > Screen in Settings: the screen the pointer touches, the main screen, or a named one. The launcher opens there too. (#99, fixes #63)

### Fixes

- Wisp no longer quits, and the dock no longer gets stuck, when the dock changes while one of its menus is open. The dock keeps updating while a menu or a "Run as administrator" prompt is open. A crash now leaves a note in `wisp.log`. (#93, fixes #91)
- Windows Terminal and other Microsoft Store apps whose windows don't name their app now group with their pinned icon, and start from the dock. Before, a pinned Terminal did nothing when clicked. Pins made from such an app move to it on their own. (#73, by @Kendoismebutmaybenot)
- The dock shows when the pointer reaches the bottom of a screen with another screen below it. (#88, fixes #70)
- A fullscreen app on another screen no longer hides the dock. (#93)
- Switching to an app that has stopped responding no longer freezes the dock. (#93)
- Quitting no longer stalls for seconds with Keep the dock visible on.
- The dock stays while one of its menus is open, instead of sliding away under it.
- The dock no longer gets stuck when the display scale changes while the launcher opens or closes.
- Typing after closing a Wisp menu, such as opening Settings from the tray icon, no longer leaves the launcher half drawn and the dock gone. (fixes #58)
- The dock redraws at once after changing its icon size or turning autohide off, instead of showing a cut-off or empty dock for a second or two. (#93)
- The dock uses less CPU: it no longer wakes ten times a second to read the clock, volume and battery, no longer works while you drag other windows, and hides and restores the taskbar without holding up its own drawing. (#93)
- The volume sliders in the launcher follow the mouse while you hold the button, even past their ends, instead of jumping only when you let go. Clicking the speaker beside the main volume mutes or unmutes. (#98, by @dogancemd)
- Setting the volume to 0% mutes, as the Windows volume slider does. Before, some devices still played quietly at the lowest level. (#98, by @dogancemd)
- Pressing a toggle in the launcher many times in a row, such as Bluetooth, Wi-Fi, dark mode or play/pause, no longer keeps Windows switching for seconds afterwards: only the last press is applied. (#78)
- The launcher's backdrop and border look the same at the bottom and center of the screen, in both light and dark themes. (#75, fixes #45)

### Thanks

@Kendoismebutmaybenot and @dogancemd contributed their first pull requests to Wisp in this release: #72 and #73, and #98. @RayTrunk and @SorbetMango came back with #57, #81 and #82.

## 0.7.0 - 2026-11-12

### New

- **Arrange the dock your way.** Drag the launcher, apps, notification icons, status and clock to any place in the dock. The order is saved. (#65)

  <img src="https://github.com/SumirSeth/wisp/raw/v0.7.0/assets/0.7.0/dock-rearranged.png" width="513" alt="The same dock in three orders, with pinned File Explorer and Helium before running Paint and Notepad">

- **Choose your status icons.** Sound, battery, Wi-Fi and Bluetooth sit together in one 2x2 group. Hover for details, scroll over sound to change the volume, click to open Now. Each can stay in the group, get its own icon, or be hidden: in Settings, under Status. Own sound and battery icons show their percentage, and Wi-Fi shows its signal. (#64, #66, #67)

  <img src="https://github.com/SumirSeth/wisp/raw/v0.7.0/assets/0.7.0/status-options.png" width="317" alt="The status group as a 2x2, as 2x1 with sound and battery on their own, as four own icons, and with battery hidden">

  <img src="https://github.com/SumirSeth/wisp/raw/v0.7.0/assets/0.7.0/settings-status.png" width="588" alt="The Status settings: a switch to group status icons and a choice for each icon">

- **Pin apps to the dock.** Right-click an app and choose Pin to dock. Pinned apps stay in the dock, before running apps, and start with a click. (#54, by @SorbetMango, fixes #31)
- **Rearrange apps by dragging.** Drop an app among the pinned apps to pin it there, or among the running apps to unpin it. (#65, by @SorbetMango, fixes #32)
- **Wi-Fi and Bluetooth in Now.** Pick a network to connect, entering its password right there, or a Bluetooth audio device to connect or disconnect it. Turn Wi-Fi and Bluetooth on or off. Type "wifi" or "bluetooth" in the launcher to go straight there. (#68)
- Apps with more than one window open show a second dot under their dock icon. (#55)
- The autohide dock starts to slide in sooner when you move the pointer to the bottom edge. (#25, by @RayTrunk, fixes #20)
- Dock icons grow in as an app appears and shrink away as it closes, while the apps beside them slide over to make room. The dock and its notification flyout settle in with a small bounce, unless Windows animations are turned off.

### Thanks

@SorbetMango contributed their first pull request to Wisp in this release, and the dragging in #65 started from their fork.

## 0.6.1 - 2026-11-09

### Fixes

- The release zip has Wisp's files at its top level, so the install path stays the same across updates. (#50)
- Wisp installed with winget updates through `winget upgrade` instead of the Update button in Settings. (#50)

## 0.6.0 - 2026-11-09

### New

- **See an app's windows.** Hover an app with several windows to list them. Click one to switch to it, or middle-click to close it. (#21, by @JulienMaille)
- **Choose the dock's size.** Set the app icon size in Settings, from 24 to 40. The dock's height, spacing and status area scale with it. (#39, by @JulienMaille)

### Fixes

- Wisp hides the taskbar reliably when it starts. Before, the taskbar sometimes stayed visible for several seconds, especially with a second screen. (#30, by @RayTrunk, fixes #28)
- The Windows taskbar no longer flashes when you switch the dock between autohide and Keep the dock visible. (#24, by @RayTrunk, fixes #18)
- Notification icons keep reaching Wisp when Explorer shows its taskbar. (#38, fixes #19)
- Right-clicking the dock no longer shows a "Wisp" title strip across its top. (#34, by @RayTrunk, fixes #33)
- The best match stays selected while typing in the launcher when the mouse rests over the results. Move the mouse to highlight another result. (#36, fixes #35)
- Time searches now find English city names on non-English Windows, while still finding names in the Windows display language. (#37, fixes #26)
- The settings app is a third smaller to download (15.2 MB → 10.0 MB). (#46)
- Updates download the release zip, and Wisp tells you where to get Settings if it is missing. (#47)

## 0.5.0 - 2026-11-07

### New

- **Keep the dock visible.** A new option in Settings keeps the dock on screen and reserves its space, so maximized windows stop above it instead of going behind it. Full-screen apps still hide it, including apps that go full screen from a maximized window. (#9)
- **Click the app in front to minimize it**, like a taskbar button. Click it again to bring it back. (#14, by @JulienMaille)

### Fixes

- Wisp now hides the taskbar when you start it from the Start menu. Before, it could fail with "Could not find primary taskbar". (#8)
- Clicking an app in the dock now switches to it while Action Center, Start or search is open. (#13, by @JulienMaille, fixes #11)
- Dock icons keep their place when clicked instead of moving to the front. (#5, by @JulienMaille)
- Tray icons are sharp instead of pixelated. (#3, by @JulienMaille, fixes #2)
- Windows 10: icons and text use the Windows 10 fonts instead of drawing as boxes. (#10, for #1)
- The tray no longer comes up empty after starting Wisp from the Start menu. (#9)
- Turning "Keep the dock visible" on or off no longer freezes the dock and launcher for up to two seconds. (#9)
- Taskbar hiding retries reliably after Explorer restarts and display changes. (#8)
- An icon no longer stays raised after hovering the hidden-icons arrow. (#16)
- The "Show hidden icons" tooltip no longer covers its own flyout. (#17)
- Configs from older versions pick up new settings from the defaults. Configs from Wisp 0.3 keep the taskbar as before. (#8)

### Thanks

@JulienMaille contributed their first pull requests to Wisp in this release: #3, #5, #13 and #14.

## Earlier releases

See the [releases page](https://github.com/SumirSeth/wisp/releases) for 0.4.2 and earlier.

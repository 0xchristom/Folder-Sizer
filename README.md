<p align="center">
  <img src="assets/windows.svg" alt="Windows x64" width="154">
</p>

<h1 align="center">Folder Sizer</h1>

<p align="center">See which folders take up the most space as you browse File Explorer.</p>

<p align="center">
  <strong><a href="https://github.com/0xchristom/Folder-Sizer/releases/latest">Download for Windows</a></strong> ·
  <a href="#refresh-policy">Refresh policy</a> ·
  <a href="#build-from-source">Build from source</a> ·
  <a href="LICENSE">MIT license</a>
</p>

Folder Sizer is a native Rust utility for Windows. The installer, Start menu entry and tray icon use the name **SizeShelf**. Open a local folder and a compact window lists its contents by size. SizeShelf saves directory totals in SQLite, so you can return to a folder days later and read the previous results without waiting for another scan.

<p align="center">
  <img src="assets/screenshots/popup.png" width="248" alt="SizeShelf popup with Footage, Exports and Audio sorted by size">
  &nbsp;
  <img src="assets/screenshots/settings.png" width="530" alt="English settings showing the display mode, refresh interval, startup option and index location">
</p>

*Native Windows controls captured with sample data. The example uses a custom index location.*

## Getting started

1. Download the **setup.exe** asset from the [latest release](https://github.com/0xchristom/Folder-Sizer/releases/latest). Run it under your regular Windows account. The installer is unsigned.
2. Open a small local folder in File Explorer. The popup follows the active window automatically. Click **Size** or **Name** to change the sort order. Drag a window edge to resize it.
3. Press **F5** with the popup focused for an immediate measurement. To change the refresh interval, click the tray icon or open **SizeShelf** from Start.
4. Right-click the tray icon to switch display modes, refresh the last Explorer window, change startup behavior or exit.

English is the default for setup and the application. In **Settings → Language**, choose **Polski** or **System default** if preferred. Existing language choices survive upgrades.

### Popup or Explorer column

The popup shows immediate files and folders. File lengths come from the current directory listing. Folder totals come from saved measurements. A dash means there is no verified total yet. An ellipsis indicates pending work, **≈** marks an incomplete result, and **0 B** is a measured zero.

**Explorer column** writes complete totals to the current view’s **Size** column. Use Details view. This mode relies on [IFolderView2::SetViewProperty](https://learn.microsoft.com/en-us/windows/win32/api/shobjidl_core/nf-shobjidl_core-ifolderview2-setviewproperty), a legacy Shell interface whose behavior varies between Windows builds. Use the popup if values disappear after navigation or sorting.

## Refresh policy

| Setting | When a folder is measured |
| --- | --- |
| Manual | On explicit refresh. Saved totals remain visible between scans. |
| Every 24 hours | Default. Missing or expired totals are queued after you pause in a folder. |
| Every 72 hours | The same rule with a three-day lifetime. |
| Every 7 days | Reuse a measurement for up to one week. |

The interval is a freshness check for the active view. It does not trigger a daily sweep of every drive. Automatic mode waits about 1.7 seconds after navigation before queuing recursive work. Opening a drive root for the first time can still be expensive. Choose **Manual** before browsing a large volume if you want to control when scans begin.

The optional folder list in Settings is for independent schedules that run even when Explorer is closed. These continue in Manual display mode. Leave the list empty if you only want updates while browsing.

## Storage and accuracy

- **Location.** The default index is `%LOCALAPPDATA%\SizeShelf\sizes.db`. Use **Settings → Index database → Change** to move it to a private folder on a local fixed drive. The destination must not already contain a file named `sizes.db`.
- **Privacy.** The database stores directory paths, identities, counts, totals and timestamps. The scanner reads directory metadata and does not index file contents. Uninstalling through Windows Apps & features leaves the database and preferences in place.
- **I/O.** Browsing reads immediate entries and verifies directory identities. A scan walks the selected trees at low priority, stages results in SQLite temporary tables and commits completed changes. Large scans can produce temporary disk writes. Cancelling rolls back unfinished work.
- **Counting rules.** Totals use logical file lengths. Hard links count once per directory entry. Junctions and other reparse points are skipped. Protected directories can produce partial results. The total may differ from allocated disk space.
- **Compatibility.** The primary target is Windows 10 22H2 x64 with local NTFS storage. Network locations, libraries and search results are outside the supported scope.

## Implementation

| Crate | Responsibility |
| --- | --- |
| [engine](engine/src) | Directory traversal, identity checks, snapshot transactions and WinSQLite3 access |
| [view](view/src) | Explorer events, the native list view, tray commands and background scan queue |
| [app](app/src) | Settings, explicit measurements, scheduled scans and command-line handling |

The view process listens for Windows events outside Explorer. It requires no injected DLL or system service. A shared scanner lock serializes measurements and database moves.

### Command line

Run these examples from PowerShell after installation.

~~~powershell
$app = "$env:LOCALAPPDATA\Programs\SizeShelf\sizeshelf.exe"
& $app --settings
& $app --scan "D:\Projects"
Start-Process $app -ArgumentList '--measure "D:\Projects"' -Wait -PassThru
~~~

`--scan` opens a progress window. `--measure` runs without a window and returns exit code 0 on success or 1 on failure. `--due` processes scheduled folders whose deadlines have passed.

## Build from source

Use stable Rust with the `x86_64-pc-windows-msvc` toolchain, Visual Studio C++ Build Tools and a Windows SDK. Windows supplies WinSQLite3. Packaging also requires Inno Setup 6 with Polish language support.

~~~powershell
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --release --locked
cargo build --workspace --release --locked
.\scripts\Build-Installer.ps1 -Compiler "C:\Program Files (x86)\Inno Setup 6\ISCC.exe" -Release .\target\release -Destination .\dist
~~~

Tests cover identity changes, reparse points, cancellation, rollback, persistence across restarts, refresh scheduling, sorting and native window resizing. Check Explorer column behavior on the intended Windows build before deployment.

## License and origins

Released under the [MIT license](LICENSE). SizeShelf is an independent Rust port based on the MIT-licensed [DirSize for Explorer](https://github.com/ducky0518/dir-size-for-explorer). The original notice is preserved in [NOTICE](NOTICE).

# Still Browser

Still is a lightweight Windows browser with a native Rust interface. It uses the installed Microsoft Edge WebView2 Runtime to render websites. The new-tab page shows recent visits, saved sites, and search.

## Run

Install stable Rust with the MSVC toolchain, the Visual Studio C++ build tools with the Windows SDK, and the Evergreen WebView2 Runtime if it is missing. Build and launch from the project directory on Windows 10 or 11. [Rust setup](https://rustup.rs/) · [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/)

```powershell
cargo build --release --locked
.\target\release\still.exe
```

Opening Still again or pressing `Ctrl+N` opens another window with the same profile. Windows share bookmarks, history, site data, and the memory saver setting. Still saves profile data under `%LOCALAPPDATA%\StillBrowser`. Use `--profile` to start with separate site data and a separate browser process. You can also pass an address on startup.

```powershell
.\target\release\still.exe --profile .\target\local-profile https://example.com
```

Use `--create-shortcut` to create a Windows launcher named **Still** with the app’s icon.

```powershell
.\target\release\still.exe --create-shortcut .\target\release\Still.lnk
```

## Browsing

| Action | Shortcut |
| --- | --- |
| Focus the address bar | `Ctrl+L` or `Alt+D` |
| Open another window | `Ctrl+N` |
| Open, close, or reopen a tab | `Ctrl+T`, `Ctrl+W`, or `Ctrl+Shift+T` |
| Switch tabs | `Ctrl+Tab`, `Ctrl+Shift+Tab`, or `Ctrl+1` through `Ctrl+9` |
| Go back or forward | `Alt+Left` or `Alt+Right` |
| Open the Still start page in the current tab | `Alt+Home` |
| Reload | `Ctrl+R` or `F5` |
| Find text on the page | `Ctrl+F` with the page focused |
| Bookmark the page | `Ctrl+D` |
| Open Downloads | `Ctrl+J` |
| Open the browser menu | `F10` |
| Toggle full screen | `F11` |

Searches from the address bar and new-tab page use Google. Entering an HTTP or HTTPS address opens it directly. The browser menu contains bookmarks, recent addresses, and memory controls.

Click an empty search field or press **Ctrl+L** to see your recent searches. Typing filters the suggestions using your local address history. Click a suggestion or use the arrow keys and **Enter** to search again. **Esc** closes the list. **Clear address history** also removes the searches used for suggestions.

The new-tab page shows the latest visit per site below the search field. The **History** menu contains the full list. Choose **Add site** to save an address and an optional name. Saved sites appear on the home page and in the **Bookmarks** menu. Right-click a saved tile to remove it.

The left bookmark rail starts in icon-only mode. Click its top button or press `Ctrl+Shift+B` to expand it for names and **Add site**. Scroll within the rail when the list is longer than the window. The star or `Alt+Shift+Home` takes you to **Saved sites** on the home page.

Home tiles use the site's favicon when available. Still caches up to 32 small icons per profile. It can request a visible site's standard favicon directly without opening the page or using an icon service.

Open the home-page gear or **Settings** in the browser menu to choose a browser color and a matching, solid, or custom-image home background. Still imports PNG, JPEG, and BMP files locally. It stores a resized copy up to 960 × 540 pixels so the original can be moved and the wallpaper uses bounded memory.

## Extensions

Still ships without third-party extensions or preinstalled userscripts. Add extensions from the Chrome Web Store or import userscripts through Still's Userscripts manager.

On a Chrome Web Store listing, **Add to Chrome** opens Still’s permission review on English listings. The four-square **Extensions** button also works from any listing through **Install this Web Store extension**. To install from a copied link, choose **Install from Chrome Web Store** and paste the link. Still streams downloads to disk and verifies the signed CRX3 package and listing ID before showing the review. Packages can be up to 128 MiB before extraction and 256 MiB after extraction.

Each installed extension has an entry for enable, disable, and removal. Extensions with a declared popup can open it in a separate window. An extension with a toolbar action and a single declared sandbox page can open that page in a tab. Both can pin their icons to the toolbar. The popup uses a WebView only while open. Extension settings, when provided, open in a tab. Installs and toolbar pins are saved per profile.

Still supports Manifest V3 packages and uses the WebView2 extension APIs. Chrome-specific toolbar action events, dynamic badges, side panels, and automatic extension updates are outside current support. [WebView2 extension API](https://learn.microsoft.com/en-us/microsoft-edge/webview2/reference/win32/icorewebview2profile7)

## Userscripts

Choose **Userscripts** from the browser menu or press `Ctrl+Shift+U` to open the manager in a separate window. Choose **Import file** for a local UTF-8 `.user.js` file, or choose **New script** to start with a template. Select a script to view and edit its code. Edit the metadata in the code to change its name, site rules, or timing, then choose **Save changes** or press `Ctrl+S`. Use **Site rules** to review the saved rules. Imports and new scripts start disabled. Use **Enable**, **Disable**, or **Delete** and reload matching pages to apply changes. Importing another file with the same `@name` and `@namespace` replaces that script and disables it until you enable it again.

Still runs scripts on matching top-level HTTP and HTTPS pages. It supports `@match`, wildcard `@include`, `@exclude`, `@exclude-match`, and the `document-start`, `document-end`, and `document-idle` values for `@run-at`. Scripts run in the page context and can use ordinary browser APIs, `GM_addStyle`, `GM.addStyle`, `GM_log`, `GM_info`, `GM.info`, and `unsafeWindow`. Choose files from sources you trust.

Still supports HTTPS `@require` libraries and callback-based `GM_xmlhttpRequest` for text and JSON. On enable, review the library URLs and `@connect` hosts. Still downloads the libraries once and uses the profile’s cached copies on reload. Still can make cross-origin HTTPS GET, HEAD, and POST requests to named `@connect` hosts without browser cookies. Scripts that declare other unsupported features, such as `GM_setValue` or `@resource`, show an import error. [Tampermonkey metadata and API reference](https://www.tampermonkey.net/documentation.php)

## Memory behavior

- An untouched new tab runs entirely in the native interface. Still starts WebView2 when it has a page to render.
- At startup, the selected tab loads first. Other restored tabs keep their address and title until you select them.
- Memory saver asks WebView2 to suspend an eligible tab as soon as it goes into the background. Tabs that are loading, playing audio, downloading, or waiting on a site-opened popup stay awake until that activity ends. Selecting a sleeping tab resumes it. Turn off **Sleep background tabs** in the memory saver menu to keep background pages running. [Microsoft’s WebView2 performance guidance](https://learn.microsoft.com/en-us/microsoft-edge/webview2/concepts/performance)
- **Release inactive tabs** is enabled by default. After ten seconds, eligible sleeping tabs drop their WebView2 controller and reload from their address when selected. A page with Back or Forward entries, detected draft input, or protected activity keeps its controller. Still checks for edits locally and never copies form values into browser state. Sites can keep additional state in scripts. Choose **Keep tab loaded** from the tab’s context menu when you want to preserve a live page, or turn off automatic release in the memory saver menu.
- The tab context menu can unload an inactive tab. This closes its WebView2 controller. Reopening the tab loads its address again, so back history and unsaved changes may be lost.

For memory measurements, sample the Still process and its WebView2 descendants together. Record the same pages, timing, and memory counter for each run. WebView2 can keep shared processes alive while controllers come and go.

## Checks

```powershell
cargo fmt --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
```

## License

Still's source is available under the [MIT License](LICENSE). Dependencies and the Microsoft WebView2 Runtime are distributed under their own terms.

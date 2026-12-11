# M4.3 installed Windows acceptance: backup, restore and redacted export

## Artifact and environment

- **Archive:** `workbench-desktop-0.0.0-eb731f1-x86_64-pc-windows-msvc.zip`, SHA-256 `275c6d6a949699b4107ade18206cdece586bb744b7142271346041217b9644a3`. The source copy in `t3-c75165f7…\target\m43\dist` was left unchanged and still has the same hash afterwards. A verified copy is in `archive\`.
- **Installed exe:** `%TEMP%\m43-qa-8c287c08\install\workbench-desktop-0.0.0-eb731f1-x86_64-pc-windows-msvc\workbench-desktop.exe`
  - SHA-256 `c92b920f0fead969f5245a00a7ce16d009eb3a83eca5e418a4f369efd08eed82`, 21,250,560 bytes.
  - BUILD-INFO: commit eb731f1632d7, release build, unsigned, project format 4.
- **OS:** Windows 11 Pro 10.0.26200, x64, pt-BR UI and keyboard layout.
- **Isolation:** the app ran outside any source or build tree, with `APPDATA`, `LOCALAPPDATA` and `TEMP` redirected under `profile\`. All data was synthetic, served by loopback origins on 127.0.0.1, 127.0.0.2 and 127.0.0.3, port 18766. No project CA was created.

## How the window was driven

All actions targeted the app's own window (hwnd 7472450, pid 18328) and its file dialogs. No global SendInput was used, and the mouse was never touched.

- **Buttons, checkboxes, radio buttons and list rows:** UI Automation Invoke, Toggle and SelectionItem patterns.
- **Text input:** UIA `SetFocus`, then `PostMessage` of `WM_KEYDOWN`, `WM_CHAR` and `WM_KEYUP` to the window. The app ignores UIA `ValuePattern.SetValue`.
- **Ctrl+Shift+E (the only way to open the export panel):** `AttachThreadInput` to the app's UI thread and `SetKeyboardState` with Ctrl and Shift held for about 500 ms. Ctrl, Shift and E key messages were posted to the window, then the keyboard state was restored and the thread detached.
- **Save and Open dialogs:** `WM_SETTEXT` on the filename edit, then `WM_COMMAND IDOK`. The Windows "replace?" task dialog was confirmed with `BM_CLICK` on its "Sim" (Yes) button, so the app's own guard made each decision.
- **Screenshot:** one `PrintWindow` capture of this window, restored off-screen without activation.

## Results (window coverage unless marked)

1. **Capture:** Start capture via Invoke. Six exchanges were captured live: GET /alpha, POST /beta (with body), GET /gamma, GET /delta, GET 127.0.0.2/epsilon and GET 127.0.0.3/zeta.
   - Sensitive headers sent: Authorization, Cookie, X-API_KEY, apikey, cOOKIE (on /delta), Proxy-Authorization and X-Session-Token. Every origin response sets Set-Cookie.
   - The stored header names are lowercased by the HTTP/1.1 parser.
2. **Scope:** rule out-of-scope `127.0.0.3` and rule in-scope `127.0.0.2`. Rows were labelled 6 Out, 5 In, and 1–4 Unlabelled.
3. **Note:** exchange 2 saved as Orange, "qa note 42 for beta" ("Saved the annotation of exchange 2").
4. **Saved filter:** "qa host two" = `host = 127.0.0.2`. Saving was refused while capture was listening ("Another project action is still running"); it saved after Stop.
5. **Backups:** Back up… to `data\backup.wbproj`. Then a second backup to `data\backup-live.wbproj` while the listener was running; the listener stayed running.
6. **Restore:** Restore… from `backup-live.wbproj` to the fresh path `data\restore-dest\restored.wbproj` ("Restore saved to …"). The live source stayed open.
7. **Reopen** via Open… The restored project has the same project ID (67c873a8), 6 rows with the same scope labels, the Orange note on #2, identical #2 headers, and "Apply qa host two" filters to #5.
   - DB corroboration (read-only, separate from window coverage): every table in source and restored is identical both before and after the first reopen. That covers exchanges, headers, bodies, connections, scope_rules, exchange_annotations and saved_history_filters.
8. **Marks:** #5 marked while the saved filter hid the other rows; #1, #2 and #6 marked after clearing it. Status: "4 exchanges marked for export".
9. **Export panel defaults:** JSON selected; Include bodies and Include sensitive headers both off.
   - Preview: "JSON · 4 exchanges: #1, #2, #5, #6 · 16058 bytes · SHA-256 ee834492…3c40".
   - 10 sensitive values omitted. 5 bodies listed with committed ranges, all complete, content omitted.
10. **Refused destinations:** each attempt was confirmed through the Windows replace prompt, then refused by the app; every file's hash was unchanged and the preview was kept.
    - `restored.wbproj` (open project): "this is the project's own file".
    - `backup.wbproj`, `backup-live.wbproj` and `source.wbproj`: "this file is a workbench project or backup".
    - `source.wbproj-wal`: "this name is a project companion file".
11. **Export** to `exports\marked-default.json`: 16,058 bytes, SHA-256 `ee834492b6ffe35f388cfed61e57da340004b37915376e03d559fb6c0c353c40`. This equals the preview line and the receipt.
    - File check: IDs [1, 2, 5, 6], so #3 and #4 (with cOOKIE) are absent.
    - The sensitive headers listed above are present by name with null values. Ordinary headers keep their values: x-trace, content-type, x-origin-info.
    - 0 "SECRET" strings. No note, colour, scope or saved-filter data.
12. **Opt-in:** toggling Include sensitive headers shows a clear-text warning and a stale notice, and Export is refused until the next preview. The second preview reports "Included sensitive headers: 10 values".
    - Export to `exports\marked-with-sensitive.json`: 16,642 bytes, SHA-256 `90e6a58e…9453`, equal to the receipt. Same 4 IDs, 10 secret values present, bodies still omitted.

## Observations and limitations

- The export panel opens only with Ctrl+Shift+E. It has no pointer or UIA entry point; the export bar offers only "Clear marks". That is an accessibility and discoverability gap.
- The preview's summary line (IDs, size, SHA-256) and the exact-output rows are not exposed to UIA: their Text elements have empty names, and the Document has no row children. Preview-to-file SHA equality was therefore read from a PrintWindow screenshot (`window-after-export.png`) plus the receipt status bar.
- Text edits ignore UIA `ValuePattern.SetValue`. Posted keys follow the active pt-BR layout and lose Shift/AltGr, so the inputs used only unshifted characters, and the planned `method = POST` filter was replaced by `host = 127.0.0.2`.
- Saving a filter is blocked while capture is listening.
- The window was the foreground window from launch even though it was started minimized.
- The exact-output document was not scrolled through. Bodies opt-in, CSV format, and macOS/Linux were not exercised.

# Changelog

All notable, user-visible changes. Versions follow semantic versioning;
0.x while the app is finding its shape.

## [Unreleased]

### Fixed
- Release builds no longer hand the signing and notarisation secrets to every step of the job. Only the steps that import the certificate and store the notary credentials see them, checkouts no longer leave a token in the repository config for build scripts to read, and the temporary signing keychain gets a fresh password each run instead of a fixed one.
- The command line tool can now take a delivery password from standard input with `--password-stdin`, so it stays out of the process list and shell history. `--password` still works but warns that it exposes the password both ways.
- A shipped release now ignores the update test hooks in its environment. Nothing that can set the app's environment can point the updater at a different repository, make it think it is an older build, or choose what opens the new app after an update.
- The settings file, the delivery and ingest ledgers and the log are now readable only by your account. They hold delivery hosts and user names, folder paths and caption history, and the default permissions left them readable by every other account on the Mac. Files written by older versions are tightened the next time they are saved.
- Choosing plain FTP for a delivery target now warns, in Settings and in the command line tool, that the password and the photos travel unencrypted and that FTPS or SFTP should be preferred when the desk offers either.

## [0.2.7] — 2026-12-18

### Fixed
- Retrying an ingest that partly failed no longer collides with the good copies already at the destination. Files that match the card exactly are reused and verified, only the missing files and destinations are copied, and a different file with the same name is never touched.
- "Only new photos" no longer skips a photo just because its first and last pieces match an earlier import. A photo is skipped only when its full contents match a previously verified copy. Photos imported by older versions may be offered once more, then they are recorded properly.
- A backup copy is now checked against the original verified digest. If the primary copy changes before the backup is made, the backup is not published and the ingest does not count as complete.
- An ingest with unreadable or skipped files no longer reports full success or says the card is safe to eject. The result now says plainly whether it verified, finished with skips, hit a durability or history warning, or is incomplete.

## [0.2.6] — 2026-12-10

### Fixed
- Moving through photos one by one is much faster. A full-screen preview used to spend about a quarter of a second being shrunk on the CPU to almost the same size; it is now handed to the screen as decoded, so the photos preloaded ahead of you are ready in time. Holding the arrow key at four photos a second, every photo now shows its full preview right away (before, only about a third did, and some took half a second).
- Jumping to a photo that is not preloaded shows the camera's screen-size preview within a few hundredths of a second instead of the blurry thumbnail, and the full preview replaces it shortly after.
- Measured on real Lead-folder CR3s with a headless copy of the arrow-key preview requests: holding the arrow key at 4 photos a second, all 59 steps showed the full preview with no wait (before: 21 of 59, the slowest 485 ms).

## [0.2.5] — 2026-12-10

### Fixed
- Thumbnails and previews for Canon CR3 and Fujifilm RAF files now appear much sooner. Apature reads only the file's small header and the one embedded preview it needs, instead of loading the whole RAW (about 20 MB per CR3) for every thumbnail. A file cut short mid-copy still shows an error instead of crashing.
- Reopening a folder you have already viewed shows thumbnails straight from the cache without touching the original files.
- The photos on screen load first: background warm-up of the rest of the folder waits until the visible thumbnails are done, and no more than four photos are read from the drive at once.
- Measured on a real 3,887-photo CR3 folder on an external SSD: all thumbnails ready in 22.6 s (was 89.0 s), reopening the folder finishes its work in 9.4 s (was 81.6 s), and a 1,292-photo folder takes 8.0 s (was 49.7 s). The time before the contact sheet first appears is unchanged.

## [0.2.4] — 2026-12-09

### Fixed
- Opening a large folder is far faster: EXIF and embedded marks are now read from each photo's header bytes only, instead of loading every RAW and JPEG whole before the contact sheet appears. A 994-pair folder that pulled roughly 40 GB off the drive to open now reads a few tens of megabytes, with the same values shown.

## [0.2.3] — 2026-12-09

### Fixed
- Exporting a photo onto itself is now refused. An export whose output would land on the source photo, one of its variants, or its sidecar stops with an error instead of overwriting the original, even when overwrite is allowed.
- Replacing a photo during ingest keeps its original dates, and a TIFF whose header repeats its image strips to inflate the decode is refused before it can use far more memory than the picture needs.
- An orientation fix that cannot be patched into a JPEG now falls back to a fresh metadata block with a warning, and an XMP packet that is not valid UTF-8 stops the write instead of being silently replaced.
- Folder delivery no longer follows a planted symlink at its temporary path, and the marking worker survives a bad job instead of dying quietly with marks stuck pending.
- Ingest now reports when a copy only partly synced to disk instead of calling it a full success, the already-copied record is far harder for two different photos to collide on, an extreme crop no longer crashes, and an FTP server refusing binary mode now fails the delivery instead of corrupting it silently.
- A folder scan that could not read part of the tree no longer reports a clean, verified ingest: the unreadable parts are listed as warnings, the run is marked not fully verified, and the completion summary says so.
- A companion file (such as a WAV or XMP sidecar) that exists but cannot be checked is now recorded as skipped with a reason, and its photo is not marked as already copied, so it is offered again next run instead of vanishing silently.
- Exports that had to fall back partway — unreadable edits, a crop that could not be applied, a RAW file that fell back to its preview, metadata that could not be written — now list each fallback as a warning, and sending after export waits for confirmation when warnings exist instead of delivering a quietly degraded file.
- Exports and extracted previews that keep the camera's EXIF no longer carry its embedded thumbnail, its GPS location, or stale artist/copyright text: the thumbnail chain and location pointer are removed and the rights are rewritten to match the caption data being written. If a block cannot be cleaned safely, a fresh minimal block is written instead.
- Sidecars written by other tools are read and edited correctly even when they use single-quoted values, bind a namespace to an unusual prefix, or write a property as an empty element: marks and captions update in place instead of being missed or duplicated.
- Writing marks or captions into a photo or sidecar now keeps the file's permissions (a private or read-only file stays that way), writes through symlinks to the real photo instead of replacing the link, and keeps hardlinked copies in sync.
- A photo file that is truncated or whose drive drops out while it is being read now reports an error instead of crashing the app.
- Delivery to an unreachable or stalled server now gives up with a clear error instead of hanging forever, a delivery in progress can be cancelled, and testing a delivery destination no longer freezes the app while it waits.
- Opening, refreshing, or switching to a folder no longer freezes the app while it scans: the window stays responsive with an "Opening…" status and the photos appear when ready, with the cursor and selection restored after a refresh.

## [0.2.2] — 2026-12-06

### Fixed
- A volume that lists a folder but refuses to read the files in it (some cloud and network drives behave this way) no longer shows every photo as 0.0 MB with blank EXIF. A file whose size cannot be read now shows as size unknown, the inspector says when EXIF could not be read instead of looking like the file has none, and unreadable photos share one status line asking you to check the drive. Ingest skips a photo it cannot size, with the reason shown, instead of counting it as an empty file.

## [0.2.1] — 2026-11-17

### Fixed
- Opening a large folder no longer hangs the inspector. Sidecar paths are now resolved from the folder scan's own listing instead of re-listing the directory on every frame, and the inspector no longer touches the filesystem to show sidecar state. A folder of thousands of photos, such as a 4,233-photo wedding folder, opens and browses without locking up the app.

## [0.2.0] — 2026-11-17

### Added
- The folder strip has an Include subfolders checkbox. With it on, the contact sheet also lists the photos inside the selected folder's subfolders. It starts off and is remembered between launches.
- TIFF and PNG pictures now appear in the contact sheet, so they can be browsed, marked and captioned with everything else. Their previews are built from at most 2048 pixels on the long side, so a very large scan is not held in memory just to fill a cell.
- TIFF and PNG exports write the source format back at full resolution: a TIFF comes out a TIFF and a PNG a PNG, decoded from the whole file rather than from the reduced preview, with crop, rotate and resize applied as they are to JPEG.
- A TIFF export keeps its bit depth and a PNG export keeps its alpha channel.
- Exported PNGs carry their metadata in an eXIf chunk and an XMP iTXt block. Exported TIFFs carry an EXIF directory, plus the XMP and IPTC fields a TIFF can hold.

### Changed
- The sidebar shows only Favorites and Folders. Recent folders are gone from it, though Apature still reopens the last folder when it starts.
- The contact sheet lists image files only: RAW, JPEG, TIFF and PNG.
- HEIC files are no longer listed in the contact sheet, since there is no HEIC preview decoder. Ingest still copies them from a card.

### Maintenance
- CI now asks for the least access it needs: read-only by default, with check-run writing granted only to the dependency audit job.

## [0.2.0-beta.1] — 2026-11-17

### Added
- The folder strip has an Include subfolders checkbox. With it on, the contact sheet also lists the photos inside the selected folder's subfolders. It starts off and is remembered between launches.
- TIFF and PNG pictures now appear in the contact sheet, so they can be browsed, marked and captioned with everything else.
- TIFF and PNG exports write the source format back at full resolution. TIFF keeps its bit depth, PNG keeps its alpha channel, and both keep the source file name, the long-side size and the EXIF, XMP and IPTC the containers can hold.

### Changed
- The sidebar shows only Favorites and Folders. Recent folders are gone from it, though Apature still reopens the last folder when it starts.
- The contact sheet lists image files only: RAW, JPEG, TIFF and PNG.
- HEIC files are no longer listed in the contact sheet, since there is no HEIC preview decoder. Ingest still copies them from a card.

## [0.1.18] — 2026-11-12

### Fixed
- A photo that breaks the decoder no longer takes its worker thread down with it. The photo is marked as failed and the next one still loads.
- Settings, the delivery list and the list of already-imported photos now say so in the log when they cannot be saved or read, instead of failing silently. A list that cannot be read is treated as empty, so "only new photos" may offer photos that were already copied.
- A JPEG header claiming an impossible size is now refused before decoding, instead of asking the machine for gigabytes of memory.
- Renaming photos that gets interrupted halfway now says which files the rollback could not put back, instead of failing silently.
- Dates read from a photo are now checked properly: an impossible date such as 31 February is ignored instead of being silently turned into 3 March.
- The signing certificate used by releases is no longer written into the checkout folder; it lives in the runner's temporary folder and is removed when the job ends.
- The release build no longer uses the deprecated deep-signing flag.
- The copy summary now says how many files kept their dates only in part, instead of hiding the warnings in the log.
- Delivery over FTP no longer uses a client library with a known command-injection flaw, and a compression library with a build-script leak is updated; both are now on versions the advisory database clears.

### Changed
- The release checks now include a dependency audit, so a library with a known vulnerability fails the build before it ships.

## [0.1.17] — 2026-11-09

### Added
- Extract JPEG Previews now says how much space compression saved when it finishes, both in the dialog's summary and in the status line.

## [0.1.16] — 2026-11-09

### Changed
- Compress extracted JPEGs keeps the preview as it came out of the RAW whenever re-encoding at that quality would make it bigger, so the box can only ever save space.

## [0.1.15] — 2026-11-09

### Added
- Extract JPEG Previews can compress each extracted preview at the Alic image compressor's JPEG quality (80 by default), so the JPEGs arrive already the size an Alic pass would leave them.

## [0.1.14] — 2026-11-09

### Fixed
- The updater no longer offers the version you already have. Release builds are now stamped as releases, so a stable 0.1.13 stops seeing 0.1.13 as an update.
- Copying to ExFAT drives (like the T7) no longer fails when the drive can't set a file's dates. The copy is kept with a warning, and any copy error now names the step that failed.

## [0.1.13] — 2026-11-09

### Changed
- The screenshot published with each release now shows a small sample shoot instead of an empty folder, so the sheet, its thumbnails and the filmstrip are visible doing their job.

### Fixed
- A photo whose file carries no EXIF at all no longer leaves the inspector saying it is still reading. The summary is read for every file when the folder opens, so an empty result now reads "No EXIF in this file".

## [0.1.12] — 2026-11-09

### Fixed
- Copying photos to an exFAT card or drive works again. Such volumes refuse the hard link Apature used to put a finished copy in place, so every photo failed with "Operation not supported (os error 45)"; the copy is now finished without that link and still never replaces a file that is already at the destination. A copy that does fail says which step failed and on which file, and a flush the volume cannot fully honour is reported as a weaker sync instead of failing the photo.

## [0.1.11] — 2026-11-04

### Fixed
- Pasting a caption or keywords into a photo whose metadata is still saving keeps what you pasted. Two partial saves for one photo used to keep only the newer one, so a paste and a caption typed in quick succession could lose the first one's headline and keywords; they are now merged field by field.
- A bulk paste or bulk caption job now always finishes. Every photo folded into a merged save reports back, so the job no longer stalls on its last photo with the progress window still open.
- Saving marks while an ingest pad writes the same photo no longer risks a mixed file. The temporary file a save writes through is now named per save, not per app, so two saves to one sidecar or JPEG cannot share a scratch file.
- Sending the same photo from two copies of Apature at once no longer risks a corrupt upload: each delivery names its own remote part file before the rename, so the two cannot interleave their bytes into one file.
- A Copy Photos Replace that was interrupted no longer makes the next Replace fail with a confusing "destination exists" error. The temporary file left by the interrupted run is cleared first, and files copied by a dead process are never reused.
- Renaming a batch of photos now stops and puts back the ones it had already moved when it finds a staging file left by an interrupted rename, instead of overwriting that file and losing whatever it held.

## [0.1.10] — 2026-11-03

### Changed
- The build number moves, so the disk image comes from the current `main`. What the app does is the same as
  0.1.9; the only changes since then are to the checks that guard a release, which no longer warn about the
  em dash the dated section heading is meant to carry.

## [0.1.9] — 2026-11-03

### Fixed
- Saving marks into a JPEG still works on a volume that has no access time, such as some network and FUSE mounts. The photo keeps its modified date and the mark is written; before, the whole save was abandoned.

## [0.1.8] — 2026-11-03

### Fixed
- Revisiting a folder is faster: a thumbnail that is already cached no longer makes Apature scan the photo again to find its largest embedded preview.
- If Apature cannot start one of its background workers the reason goes to the log and the rest of the app carries on, instead of the window closing.

## [0.1.6] — 2026-11-03

### Fixed
- The thumbnail cache now keeps itself to 2 GB: on startup the oldest thumbnails are dropped, so years of folders cannot fill the disk. A cache bigger than that shrinks to fit the first time Apature opens.
- Warm-up no longer takes every decode thread, so a row you scroll to is decoded straight away even while a large folder is being warmed in the background.
- An update that cannot copy the new app now leaves the old one exactly where it was. Before, a failed cleanup could move the old app inside the new one's folder.
- A sidecar keeps the spelling it has on disk. On a Mac, where the default volume treats `DSC_0001.XMP` and `DSC_0001.xmp` as one file, Apature used to name the sidecar with the case of the photo's extension even when Photo Mechanic had written the other one, so the path it showed, read, wrote and copied was not the name the file has. Reads, edits and Copy Photos now use the spelling that exists, and a folder copied to a case-sensitive drive can no longer pick up a second sidecar name for the same photo. When no sidecar exists yet the case still follows the photo's extension, as before.
- A self-installed update is checked before it counts: the downloaded disk image must match the SHA-256 its release notes publish, and a release that publishes none is not installed in the app at all (install it from the release page). The image is also attached without `-noverify`, so a corrupt download is refused rather than mounted. The old app is kept until the new one opens: if the new build will not launch, the previous one is put back instead of being replaced and then deleted.

## [0.1.5] — 2026-11-03

### Fixed
- Clearing the thumbnail cache now really clears it: the photos on screen are read again from their files and the background warm-up fills the new cache from scratch. Before, the sheet kept showing the old images and the new cache stayed empty until the folder was reopened.
- Switching tabs no longer leaves part of a folder uncached: a thumbnail that was queued for warm-up but dropped before it was decoded is queued again the next time the folder is on screen.

## [0.1.4] — 2026-10-28

### Added
- The contact sheet now warms the whole folder into the persistent thumbnail cache in the background, at a lower priority than visible rows and previews, so scrolling a big folder on a slow drive re-decodes thumbnails from the local cache instead of the originals. Visible rows and previews still jump ahead of warm-up work, and already-warmed photos are never re-queued when their on-screen texture is dropped.

## [0.1.3] — 2026-10-26

### Docs
- Added an AI disclosure to the README: this edition was built with help from AI coding assistants and tested by Andrew Salcedo.
- README, PRIVACY.md and docs/DECISIONS.md describe updates that install themselves in place.


### Fixed
- Caption, paste, crop and rotate no longer freeze the window: sidecar writes now run in the background, so bulk captioning (for example pasting metadata across many selected photos) stays responsive on slow volumes. A caption that fails to save now goes back to a dirty draft instead of being lost. Pull requests now also get a macOS type-check of the desktop, so macOS-only code is compiled before it merges.


### Added
- A Zoom section in Preview's right-hand panel, below Info, like Photo Mechanic's: a "Zoom:" checkbox, a slider with the steps ¼, ½, ¾, 1, 2 … 8× (1 = one image pixel per screen pixel) and Lock scrolling. Ticking Zoom jumps straight to the slider's level; unticking goes back to fit; dragging the slider rescales live around the middle of the view. Unticking and ticking again returns to the same spot and level. In Preview you can also click a point to zoom in on it, and click again (without dragging) to go back to fit. While zoomed, drag to move around (open hand, closed while dragging); the cursor is a magnifier where a click zooms. Lock scrolling (only while zoomed) keeps the same spot when you move to the next or previous photo; when it's off, each photo opens centred. The checkbox and slider follow the keyboard zoom and ⌘-scroll. The section appears only in Preview, not in the contact sheet. Scrolling no longer pans a zoomed photo; drag instead. In single view a double-click no longer toggles zoom (a single click does); Compare keeps double-click.
- The Info section shows more camera details when the photo has them, following Photo Mechanic's info panel: Firmware, Exp. Comp., Flash Comp., Program, Focus Mode, White Bal., ICC Profile, Contrast, Sharpening and Quality (for example "-0.3 EV", "Manual", "AI Servo AF", "Daylight", "sRGB", "RAW"). They come from the standard EXIF fields and, for Canon, the maker notes. A row only appears when the file has that value. ISO, aperture, shutter speed and focal length stay on the Exposure line. All rows in Info, including the file rows, now sit in one table with even spacing. Files are only read, never changed.
- The Copy Photos progress dialog shows how long the copy has taken and how fast it is going, in a small Time / Speed table like Photo Mechanic's (for example "1 min 12 sec" and "268 MB/sec"). Both update live while copying (speed is the average so far) and show the final time and average speed when the copy finishes. Copying itself is unchanged. Each copy is also recorded in apature.log: a start line (destination, file count, total bytes), an end line (done, cancelled or failed; files and bytes copied; time; average speed) and one line per file that failed to copy, with the reason. Successful files are not logged one by one.
- About Apature credits the original: "Apature, originally created by McCal-Codes" with a link to the upstream project, then "This edition by Andrew Salcedo" with a link to this fork and a short list of the changes in this edition. The copyright, licence and third-party notices are unchanged. Help › Apature on GitHub now opens this fork. The README starts with the same "About this fork" credits. `--about-dialog` opens About at start for screenshots.
- Test builds for Intel Macs too: `scripts/dmg.sh` builds one universal Apature.app (Apple silicon and Intel) and a drag-to-Applications disk image, `Apature-<version>-test-<build>-universal.dmg`, for GitHub pre-releases. `scripts/bundle.sh` accepts `APP` and `APATURE_BINARY` so it can bundle that binary without touching your local build.
- Help › Report a Bug… lets testers report a problem on GitHub: a title (required), what happened, steps to reproduce and what you expected, in white fields like the other Photo Mechanic-style dialogs. "Include system info" (on by default) shows exactly what is added: Apature's version, build and commit, the macOS version, the CPU, the shortcut layout and the focused photo's file type (its extension only, never a file name, folder or metadata). Submit opens a prefilled new issue in your browser (you sign in to GitHub there; Apature holds no token); a report too long for a link is trimmed and the full text put on the clipboard. Copy to Clipboard copies the report as Markdown. While the dialog is open, ⌘A selects the field's text and no key reaches the photos behind it.
- G closes Preview (full-screen or in the window) and returns to the contact sheet with the photo still focused and scrolled into view, like Esc, in both shortcut layouts. In the crop tool G still cycles the guides, ⌘G is still Ingest…, and G typed in a text field stays text.
- A folder tree in the sidebar, like Photo Mechanic's Navigator. "Drives & cards" is now Folders: your home folder first, then every mounted drive and card, and each favorite can be opened the same way with its triangle. Click a folder to show it in the current tab; double-click to open it in a new tab. The folder you are looking at is highlighted, the folders above it open, and it scrolls into view. Subfolders are read in the background the moment you open a row, so a slow network drive or a sleeping disk never freezes the window. Hidden folders (names starting with a dot, ones Finder hides such as Library) and packages like apps and photo libraries are left out. Right-click a folder to open it in a new tab, reveal it in Finder or add it to Favorites. After you click in the tree, the arrow keys move through it (→ opens a folder, ← closes it, Return shows it); click the photos again and the arrows cull as usual. Which folders are open is remembered, and a card appearing or going away updates the list. The tree only looks: it never creates, renames or deletes folders.
- Tools › Extract JPEG Previews from RAW Photos… (as in Photo Mechanic) saves the largest JPEG inside each selected RAW (or every RAW in the tab when nothing is selected) as a .jpg with the RAW's base name, next to the RAW or in a folder you pick. The picture's bytes are written as they are in the RAW, never re-encoded. Four remembered options control the metadata: caption and keywords from the sidecar or RAW, the RAW's Exif (camera, lens, exposure, capture date, orientation), tag, colour class and rating, and the ICC profile (sRGB when the preview has none). The JPEG is dated to the capture time. A taken name gets a number (nothing is ever replaced, and a camera's NAME.JPG counts), non-RAW photos are skipped, and the RAWs are only read. It runs in the background with progress, Cancel, and a summary of what was extracted and skipped.
- Edit › Select Tagged, Select Untagged, Select by Rating (exactly 1–5 stars, at least 2–4, any rating or none), Select by Color Class (each class by your names, any class or none), Select Cropped and Select RAW+JPEG Pairs pick from the photos showing in the current tab. In the Photo Mechanic layout they take its keys: Select Tagged ⌘T, Select Cropped ⌘⇧C, a colour class ⌘⌃1–8 (⌘⌃9 any, ⌘⌃0 none), a star rating ⌥⌘1–5 (⌥⌘6 any, ⌥⌘0 none).
- File › Copy Photos… (⌘Y) copies the selected photos to a folder you choose (remembered next time): rename on the way with the Rename Photos tokens, bring along the RAW+JPEG partner and the XMP sidecar, make dated subfolders, and choose what happens when a name is taken (skip, add a number, or replace). Files are copied byte for byte, checked, and keep their created and modified dates; the originals are never touched. It runs in the background with a progress bar and Cancel, and can write the loaded assignment pad into the copies' XMP sidecars.
- Photo Mechanic's keyboard shortcuts are now the default. If you are coming from Photo Mechanic, your fingers already know where things are: ⌘1–⌘8 for colour classes, ⌃1–⌃5 for stars, T to tag, ⌘G to ingest, ⌘M to rename. Like the old keys better? Choose Apature classic in Settings › Shortcuts and Apature will remember it. The README has a side-by-side table of both.
- In the Photo Mechanic layout every menu key is used only once: Close Window moves to ⌘⇧W and Minimize has no key, so ⌘W closes the tab and ⌘M renames, just like Photo Mechanic. Changing the layout now updates the menu bar right away, and Live Ingest in the menus works again.
- Settings › Accent: six soft accent presets (Lavender, Sage, Sky, Peach, Rose, Mist) applied to selection, links and focus in both appearances.
- A new app icon (the modern A) with three optional alternates (photo frame, aperture, field), every size and `.icns`, generated from `tools/apature_icons.py` with the accent as a parameter.
- Press kit in `docs/marketing`: hero images, social preview, feature cards, copy kit; `tools/marketing-shots.sh` recaptures the screenshot set.
- Check for updates, and install them in place. Once a day, or Apature › Check for Updates…, a toast offers the newest release. Update downloads that release's disk image, takes the app out of it, and replaces the copy you are running with it: Apature quits, the new build goes in the same place, the old app and the download are deleted, and the new version opens. There is no dragging to Applications, and Finder, the Dock and Spotlight keep pointing at the same app. If Apature cannot replace itself (a temporary copy in Downloads, a read-only disk image, or a folder it cannot write to) the toast says why and offers the release page. Updating waits for a running ingest, copy, export, send or preview extraction and refuses while one is going, because the app has to quit. Settings › General can turn the check off or include betas.
- Previews for more RAW formats, and bigger ones. Apature now finds the camera's own JPEG in Fujifilm RAF, Canon CR3 and CRW, Panasonic RW2 and Leica RWL, Olympus ORF (from the maker note), Sony SRF and SR2 and Sigma X3F, and shows the largest one by default. Hasselblad 3FR/FFF and Phase One IIQ files carry no JPEG, so their built-in RGB thumbnail is used instead. CRW, SRF, SR2, RWL, FFF and X3F files now show up in folders.
- `apature-cli preview extract FILE` writes the largest embedded preview out untouched (`--prefer smallest` or a pixel size, `--max-bytes`, `--list`), and `apature-cli preview list FILE` lists them all.

### Changed
- The left sidebar (Favorites, Recent and the folder tree) is hidden in Preview so the photo gets the room, and comes back as it was (open folders, scroll position, width) in the contact sheet. The sidebar button or ⌃⌘S still shows it in Preview if you want it there; that choice lasts until you quit and doesn't change the contact sheet's setting.
- The info panel's Capture and Files sections are now one section, called Info. It shows Camera, Lens, Exposure and Taken, followed by the file rows that used to be under Files (the RAW / JPEG / HEIC file and its size, Sidecar, and Conflict, Sent and Edits when they apply), with the same labels and behaviour. The separate Files heading is gone.
- This edition now lives in its own repository, Salcedo's Apature (github.com/Salcedoandrew/salcedos-apature). Check for Updates, Help › Report a Bug…, Help › Apature on GitHub and the "This edition by" link in About all point there, and the README and PRIVACY.md name it. The credit to the original Apature by McCal-Codes, the copyright and the licence are unchanged.
- Check for Updates now looks at this fork's releases (github.com/Salcedoandrew/apature, the same repository Help › Report a Bug… uses) instead of the original project's. Test builds call themselves `<version>-test.<build>`, like their release tags, and a test build is offered any newer test build (by build number, so test.160 beats test.99) or a newer stable, never the same or an older one, even with "Include beta releases" off. Drafts are skipped, the newest suitable release wins whatever order GitHub lists them in, and Download opens the `-universal.dmg` when a release has one. For testing, `APATURE_UPDATE_BUILD=<n>` makes the check pretend to be build n, and `--check-updates` prints which version and repository it checked.
- Copy Photos… has Photo Mechanic's Destination choices: Original folder (next to each original, where a taken name always gets a number and nothing is ever replaced), Create subfolder (SELECTS by default, inside each original's folder), This folder plus an optional sub-path, or Always pick destination (asks when you press Copy). "Open destination as a Contact Sheet" opens the copies in a new tab afterwards. All of it is remembered, and dated subfolders, renaming and the name-clash choice apply under whichever destination you pick. The text boxes are white with dark text, and the rename box starts empty with its tokens behind a Variables… button.
- Canon CR2 and some DNG files used to show a reduced or the wrong picture (sometimes the raw sensor data itself); lossless raw streams are no longer mistaken for previews, so the camera's real preview is used.
- Fujifilm RAF files now show the right camera, lens, exposure and orientation.
- Screenshots now show a real storm-damage assignment instead of test frames.
- Example outlet names removed from the export preset hint and test fixtures.
- Press Tab to show or hide the left sidebar, in the catalog and in Preview (in Preview it only lasts for that visit), like Photo Mechanic. Tab still moves between fields while you type or when a dialog is open. The menu keeps ⌃⌘S as its shortcut, and the toolbar tooltip now mentions Tab.
- Behind the scenes: reading captions and keywords is quicker (the search patterns are prepared once instead of for every photo), export reads camera data from the file it already has in memory, and there are new automatic tests for the Trash, large verified copies, folder delivery, dates and big-endian camera data.

### Fixed
- Preview's info box in the top-left corner has even padding again: its width was estimated from the number of characters, which came out too narrow, so the end of the second line (e.g. the "x" in "2560 px preview") touched the right edge. The box is now sized from the actual text, with 8 px of room on every side.
- A thin line no longer cuts across the Info panel (and the sidebar) when the filmstrip is hidden. The filmstrip's top border was drawn at a fixed height across the whole window even when the filmstrip wasn't showing; it is now drawn only along the filmstrip itself, and only while it is shown.
- Rating a photo no longer moves it. When the contact sheet was sorted (or filtered) by rating, giving a photo 5 stars sent it to the other end of the sheet and the sheet scrolled after it; in Preview the photo jumped to the end of the order, so the arrow keys had nowhere to go and Preview looked stuck. Now the photo stays where it is and the sheet stays put; choose the sort again (or refresh the folder) to re-sort. Marks are also written to disk in the background, so rating never waits on a slow drive, and anything that touches sidecars (captions, crops, copies, quitting) waits for those writes first.
- Flipping through photos in Preview no longer shows each one small and then jumps it to full size. While the sharp preview loads, the thumbnail (or a smaller preview already in memory) is drawn stretched to exactly the size and place the sharp one will take, upright for portrait frames, in fit, 1:1 and zoomed views alike, so the swap is seamless. Apature also loads the next two or three photos in the direction you are going (and one behind) ahead of time, keeps a handful in memory, and drops queued work for photos you have already flipped past, so the photo you land on always loads first.
- Single-key shortcuts now work on the Mac: T tags, X rejects, C crops, ⌥C removes a crop, V compares, Z zooms, B brightens, L loupes, S opens a burst and the bare number keys rate (or set the class, per Settings), in both layouts. Before, macOS only passed ⌘ and ⌃ shortcuts to the menus, so these showed in the menus but did nothing. Each press acts exactly once, and nothing fires while you are typing in a caption, the rename box or a dialog field.
- Marking never changes your JPEG files any more. Ratings, colour classes, tags, rejects, captions and the assignment pad for a JPEG now go to an XMP sidecar beside it (`name.xmp`, or the RAW's sidecar for a RAW+JPEG pair), the same place RAW marks already go. Marks earlier versions wrote inside JPEGs still show; a newer mark in the sidecar wins. If you want marks written into the JPEG too (Photo Mechanic's habit), turn on Settings › General › Write marks into JPEG files; it is off for everyone, including existing users, and when on it now keeps the file's created and modified dates.
- Clearing a caption, headline, keywords or any other caption field on a JPEG now sticks. With marks kept in sidecars, a cleared field used to come back from the text embedded in the JPEG the next time the folder opened; the sidecar now records the clear, and the JPEG itself is still not touched. Photos whose JPEG carries older marks than the sidecar no longer show a conflict marker either: the sidecar is the record (conflicts are still reported if you turn on Write marks into JPEG files).
- A cancelled Copy Photos shows how far it got instead of 100 %, and Compare's status names the right key to stop it (V in the Photo Mechanic layout).
- Canon CR3 files now show their capture date, camera and exposure, so Copy Photos files them in the right dated folder and ingest names using the date work for CR3 too (before, CR3 fell back to the file's date).
- The folder tree no longer shows a drive opened with nothing under it. If a drive (or the empty folder macOS keeps for it) had been looked at before the drive finished mounting, that empty or failed listing used to stick for as long as Apature ran, because a favorite on that drive already counted as being there. Apature now notices when a drive actually mounts and reads it again. A favorite on a drive that isn't plugged in says "Not connected", and an open folder says "Loading…", "No subfolders" or "Can't be read" instead of showing an open triangle with nothing below it.
- The Favorites hint ("Add the open folder with File › Add Folder to Favorites") only shows while you have no favorites.
- Opening a folder that is already open in a tab, by another path to it (a link, or Macintosh HD › Volumes › your drive), switches to that tab instead of opening a second one. If a folder failed to open while restoring tabs, the tab you were on keeps its photos instead of turning blank.
- A preview that finishes loading after you have moved on can no longer be shown in place of another photo: each result has to match the file it was made for, as well as the folder and tab. Preview also keeps the photos either side of the one you're looking at (in the sort order you see), so flipping back and forth reloads less.
- The Zoom section now shows when Preview opens in its own window. That window had no right-hand panel, so Info and Zoom were missing there. Preview also drops the small thumbnail at the top of the panel, so Zoom sits right under Info without scrolling.
- Tab now shows and hides the sidebar in the separate Preview window too. That window never received the key and had no sidebar to show; now it has both, and Tab in the main window still toggles the catalog's sidebar.
- After pressing Tab in Preview, the arrow keys change photos again straight away; before, a hidden control took the keyboard and you had to click the photo first. Tab now also shows and hides the right-hand panel (Info, Zoom, Marks) together with the sidebar, in Preview and in the catalog, as in Photo Mechanic: if either panel is showing, Tab hides both, otherwise it shows both. Preview keeps that for the session; the catalog saves it.
- Exporting or extracting a photo whose caption, keywords or other fields are too long for one JPEG metadata block (about 64 KB) now fails with a clear message instead of writing a broken JPEG and reporting success. Normal-length captions are unaffected.
- SFTP delivery now checks that it is talking to the real server before sending your password or key: the server's key must match the one in ~/.ssh/known_hosts (the file Terminal's ssh uses). An unknown server is refused with instructions to connect once in Terminal and confirm it; a changed key is refused with a warning and nothing is sent. FTP, FTPS and folder delivery are unchanged.
- Exporting several RAW files at once with "Decode RAW-only photos with the macOS RAW engine" on could mix up or lose pictures when two RAWs shared a file name (for example a/IMG_0001.CR2 and b/IMG_0001.NEF), because both used the same temporary file. Each render now gets its own.
- Renaming a photo to the same name with different capitals (shot.jpg to SHOT.jpg) is no longer refused as "a file with this name already exists".
- A damaged RAW or TIFF whose metadata claims billions of values no longer makes Apature spin for a long time reading it; only the values actually in the file are read.
- If Apature can't save its list of already-imported photos after an ingest, it now says so (a warning in the app, a line in the command-line output) instead of staying silent. The copies themselves are fine, but "Only new" may offer those photos again.
- In the IPTC-IIM block of exported and extracted JPEGs, a field longer than IIM's 32,767-byte limit is now cut at a whole character, so an accented letter or other non-English character at the cut no longer turns into garbage.


## [0.1.1] — 2026-10-25

Bugfix release for six findings from the Freebuff implementation audit.

### Fixed
- Export no longer truncates its own source: temp files are reserved exclusively with unique names, and publishing refuses to replace an existing destination when overwrite is off.
- Ingesting into a folder no longer rewrites the captions of photos from earlier shoots — the assignment pad now applies only to the photos this ingest copied.
- A verified copy can no longer replace a destination that appears mid-copy; the publish step refuses an existing file.
- Collision suffixes no longer split RAW+JPEG pairs — all variants and sidecars of a photo now share one stem.
- Export names are sanitized to a single path component, so EXIF metadata can no longer escape the chosen destination; duplicate export names are suffixed instead of sharing one file.
- Testing a folder connection no longer deletes an existing `.apature-write-test` file — the probe is uniquely named and exclusively created.

### Tests
- 16 new regression tests mirroring the audit's reproductions, including the FIFO mid-copy race and the RAW+JPEG suffix scenario. Full workspace suite: 215 passed, 0 failed.


## [0.1.0] — 2026-10-25

First full release: the build 178 tree with every finding from the ponytail audit fixed, plus the stronger implementations of the same fixes from the 188 tree. Ad-hoc signed: on first launch right-click › Open, or allow it under System Settings › Privacy & Security.

### Security
- SFTP delivery now verifies the server's host key against `~/.ssh/known_hosts` and refuses unknown or mismatched keys. It handles hashed `known_hosts` entries and negotiates the key type the server saved, with a dedicated test covering match, mismatch, unknown hosts and port sensitivity.
- Export no longer writes corrupt JPEGs when an XMP or IIM segment exceeds 64 KB — oversized payloads now fail with an error instead. All segment writers go through one shared length guard, so a future writer cannot forget the check.

### Fixed
- Parallel RAW exports can no longer swap photos through a shared `sips` temp file — each export gets a unique temp name.
- Case-only renames are no longer refused as self-collisions on case-insensitive filesystems; renames are now decided by file identity.
- A corrupt TIFF entry count can no longer freeze preview scanning — the work is capped at the bytes present.
- A failed ingest ledger save is now reported instead of swallowed, and reaches the user as a warning toast in the desktop app and a warning on the command line.
- A sidecar test that only passed on case-insensitive filesystems now reads the sidecar name the code actually writes; the birth-time assertion is limited to macOS, the only platform where creation-time preservation is implemented.

### Faster
- IPTC field regexes are compiled once into a static cache instead of on every photo read, and sidecar text is parsed once per read.
- Bulk planning reads and preview extraction run in parallel; copy loops stay sequential by design (the card reader is the bottleneck).
- Export reads each file from disk once and parses EXIF from the bytes already in memory.
- Quadratic directory scans are fixed in the sidecar lookup, the ingest caption pass and planner, the export free-name picker, and the CLI item lookup.
- Volume polling and the Live Ingest scan moved off the desktop UI thread onto a background worker.

### Tests and cleanup
- New tests for verified copies (3 MiB patterned file plus the mismatch path), trash, end-to-end delivery, big-endian EXIF reading and patching, TIFF counts, the date algorithm (epoch, leap day, 2100), and the SFTP host-key check. The full workspace suite is green: 202 passed, 0 failed.
- Dead code removed (unused IIM parsers, an unused helper, duplicated segment writers) and unused dependencies dropped; one shared `project_dirs()` helper replaces 11 copies of the same call.
- IIM field truncation now respects UTF-8 character boundaries.

### Ingest
- Card detection on mount, Ingest in its own window, day chips, a live
  example of the names the templates will produce, MB/s and time left.
- Templates with Photo Mechanic's variable names plus camera, time, weekday,
  folder, destination and ingest-day variables; persistent `{seqn}` per
  headline.
- SHA-256 verification of every copy at every destination; a ledger so a
  card is never copied twice; `-1, -2` suffix option; eject when verified.
- Keep the card's folders; copy voice memos and sidecars; a backup
  destination; GPS for every photo; the sheet opens while the copy runs.
- Live Ingest: a watched folder, files picked up once their size settles.

### Cull
- Ratings, colour classes, tags, filters, sort, tabs, undo.
- Preview fit and 1:1 with one shared magnification, compare up to four,
  loupe, view-only exposure boost, burst stacks.
- Rotate and crop stored in the sidecar and applied on export, with ratio
  presets and thirds or golden-section guides.

### Caption
- Assignment pad, code replacements with an on/off switch, keywords as
  chips with recent values, GPS, Title, Caption writer, Instructions,
  Transmission reference, Save & next, Save to selection, copy and paste
  metadata.

### Export and delivery
- JPEG or JPEG XL (via cjxl), resize, quality, EXIF, XMP and IPTC-IIM kept,
  naming templates, presets per outlet.
- Delivery to a folder, FTP, FTPS or SFTP; passwords in the macOS Keychain;
  three tries per file; a per-photo sent ledger in the inspector; resend
  failed.

### App
- Two appearances with a lavender accent, Reduce Motion, text scaling,
  higher contrast, keyboard focus rings, every function in a menu.
- Folder strip at the top, window title names the folder, toasts, unplug
  detection, a menu bar extra with live status, About with notices, a log
  file, versioned settings with a damaged-file backup.

### Known limitations
- No screen-reader support yet.
- FTPS and SFTP are untested against a real desk; Google Drive and OneDrive
  sign-in are not built (use their desktop sync folder with a Folder target).
- JPEG XL needs Homebrew's jpeg-xl installed.
- Rotation and crop are applied on export, not shown as a crop on the sheet.
- macOS only.


## [0.1.0-test.178-muse-checked.2] — 2026-10-24

Combined edition: the Muse-checked build plus the stronger implementations of the same fixes from upstream's 188 tree.

### Improved
- SFTP host-key verification now handles hashed `known_hosts` entries and negotiates the key type the server saved, with a dedicated test covering match, mismatch, unknown hosts and port sensitivity.
- A failed ingest ledger save now reaches the user: a warning toast in the desktop app and a warning on the command line.
- All JPEG segment writers now go through one shared length guard, so a future writer cannot forget the 64 KB check.
- Case-only renames are now decided by file identity (inode) instead of lowercased names.


## [0.1.0-test.178-muse-checked] — 2026-10-24

Muse-checked edition of the build 178 tree: all 20 findings from the ponytail audit of build 178 are fixed.

### Security
- SFTP delivery now verifies the server's host key against `~/.ssh/known_hosts` and refuses unknown or mismatched keys.
- Export no longer writes corrupt JPEGs when an XMP or IIM segment exceeds 64 KB — oversized payloads now fail with an error instead.

### Fixed
- Parallel RAW exports can no longer swap photos through a shared `sips` temp file.
- Case-only renames are no longer refused as self-collisions on case-insensitive filesystems.
- A corrupt TIFF entry count can no longer freeze preview scanning.
- A failed ingest ledger save is now reported instead of swallowed, and verified copies, trash, delivery and EXIF paths have new tests.
- IPTC field regexes are compiled once, bulk planning reads and preview extraction run in parallel, and export reads each file from disk once.
- Volume polling and the Live Ingest scan moved off the desktop UI thread.
- Dead code and unused dependencies removed; one shared `project_dirs()` helper.

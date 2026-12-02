# FolderSync app icon

Sky Loop is original artwork for FolderSync, distributed under the
repository’s [MIT license](../../LICENSE). It pairs a frosted sky-ice cloud
folder stepped behind a snow-white local folder on a macOS sky-to-azure
squircle, with a two-tone azure and navy circular sync loop on the front folder
face so the app sits naturally beside Finder’s blue folders and system icons.

| File | Purpose |
| --- | --- |
| `FolderSync.svg` | Full-detail master for 64–1024 px app icon slots. |
| `FolderSync-small.svg` | Simplified master for the 16 and 32 px slots. Keep the NSH brand mark copy at `apps/sync-ui/assets/icons/folder-sync.svg` in sync. |
| `FolderSync.icns` | Default macOS app icon installed by the packaging script. |
| `FolderSync-menubar.svg` | 18 pt monochrome menu bar template. Keep the NSH copy at `apps/sync-ui/assets/icons/tray.svg` in sync. |
| `FolderSync-sidebar.svg` | 18 pt monochrome Finder sidebar outline master ("Corner Loop"). |
| `FolderSyncSidebarTemplate.pdf` | 18 pt vector template PDF embedded in `FolderSync.app` and referenced by `CFBundleIcons.CFBundlePrimaryIcon.CFBundleSymbolName`. |

## Regenerate the ICNS

From the repository root on macOS with the Xcode command-line tools installed,
render both masters and build the iconset in a temporary directory.

```sh
scratch=$(mktemp -d)
icon=packaging/icon
swiftc "$icon/scripts/render_svg.swift" -o "$scratch/render_svg"
swiftc "$icon/scripts/build_final.swift" -o "$scratch/build_final"
"$scratch/render_svg" "$icon/FolderSync.svg" "$scratch/full.png" 1024
"$scratch/render_svg" "$icon/FolderSync-small.svg" "$scratch/small.png" 1024
"$scratch/build_final" "$scratch/full.png" "$scratch/small.png" "$scratch/FolderSync.iconset"
iconutil -c icns -o "$scratch/FolderSync.icns" "$scratch/FolderSync.iconset"
cp "$scratch/FolderSync.icns" "$icon/FolderSync.icns"
```

The renderer uses WebKit without opening a window. The iconset builder
progressively downsamples each master, using the small version for all 16 and
32 px slots. The intermediate PNGs and iconset are temporary build outputs.

## Regenerate the Finder Sidebar Template PDF

Compile the pure-vector template PDF from `FolderSync-sidebar.svg` in a
temporary directory using Xcode Command Line Tools only (no GUI window):

```sh
scratch=$(mktemp -d)
icon=packaging/icon
swiftc "$icon/scripts/render_sidebar_pdf.swift" -o "$scratch/render_sidebar_pdf"
"$scratch/render_sidebar_pdf" "$icon/FolderSync-sidebar.svg" "$scratch/FolderSyncSidebarTemplate.pdf"
cp "$scratch/FolderSyncSidebarTemplate.pdf" "$icon/FolderSyncSidebarTemplate.pdf"
```

Use the following SVG elements and attributes for the stroke-only master.

- One `<svg>` with the SVG namespace, positive unitless `width` and `height`,
  and a matching `viewBox` starting at `0 0`.
- Nested `<g>` groups and `<path>` or `<polyline>` shapes. Paths start with
  absolute `M` and support `L`, `C`, `A`, and `Z` (also `z`). Arc flags are
  separate `0` or `1` tokens. Polylines use finite coordinate pairs.
- Shapes inherit presentation attributes from their ancestors. They require
  `fill="none"` and `stroke="currentColor"` or `stroke="black"`. The PDF uses
  black strokes. Optional attributes are positive unitless `stroke-width`,
  `stroke-linecap` (`butt`, `round`, `square`), and `stroke-linejoin` (`miter`,
  `round`, `bevel`).

The renderer rejects transforms, CSS, other fills, and unsupported elements
or attributes before writing the PDF.

Finder on macOS 27.2 resolves `CFBundleIcons.CFBundlePrimaryIcon.CFBundleSymbolName`
for the sidebar entry of a folder watched by the Finder Sync extension. The
headless probe used macOS 27.2.1 in light and dark appearance with the default
accent color. Other macOS versions may ignore the key and show the app icon.
The key affects sidebar artwork only. The app and Dock use the app icon, and
the menu bar uses its own template. [Refresh a cached sidebar icon](../../docs/release.md#refresh-a-cached-sidebar-icon)

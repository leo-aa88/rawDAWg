# assets

Files rawDAWg ships that the owner made or that may be redistributed (ARCHITECTURE.md).

| File | What it is |
|---|---|
| `icons/favicon.ico` | The rawDAWg icon (ADR 0014), drawn by the owner and distributed under the project's license. PNG-compressed entries at 16, 24, 32, 48, 64, 128 and 256 px. The window icon, the icon in `rawdawg.exe`, the MSI's icon and the deb's hicolor icons are all taken from it. |

To replace the icon, regenerate the file from a square master of at least 256×256 px and commit
the result:

```bash
cargo xtask icon --source path/to/master.png
```

A larger master is first reduced to 256 px. The 256 px entry is then the canonical master, and
the smaller sizes are reductions of it. To start from the current icon, extract its 256 px
entry: it regenerates the file byte for byte.

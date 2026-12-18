# winget manifest

winget manifests are three YAML files (version, installer, locale) and are normally
generated rather than hand-written. We prepare the process here and submit it after
1.0.

## First submission

```powershell
wingetcreate new "https://github.com/Sockney89/mementofs/releases/download/v0.11.0/mementofs-v0.11.0-x86_64-pc-windows-msvc.zip"
```

Fill in:

- package identifier: `Sockney89.MementoFS` (must be unique),
- publisher: `Sockney89`,
- license: `MIT or Apache-2.0`,
- short description from the README,
- installer type `zip` with a portable nested installer (`mementofs.exe`).

## Each release

```powershell
wingetcreate update Sockney89.MementoFS --version 0.12.0 `
  --urls "https://github.com/Sockney89/mementofs/releases/download/v0.12.0/mementofs-v0.12.0-x86_64-pc-windows-msvc.zip" `
  --submit
```

The SHA256 comes from the release's `SHA256SUMS`. Nothing is submitted until the
maintainer decides to do it; the templates and this procedure are the preparation.

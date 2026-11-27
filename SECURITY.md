# Security Policy

English | [日本語](SECURITY.ja.md)

## Reporting a vulnerability

Please report vulnerabilities **privately**. Do not open a public issue or pull request for them.

Use GitHub's private vulnerability reporting: open the [Security tab](https://github.com/elephancube/gitignored-backup/security) of this repository and click **Report a vulnerability**. This creates a private advisory that only the maintainers can see.

Please include the affected version and OS, steps to reproduce, and the impact you expect. Do not attach real secrets or personal data; use dummy files. We will acknowledge your report as soon as we can, work on a fix, and credit you in the advisory if you wish.

## Scope

This app is offline by design and handles files such as `.env`, so the issues we care most about are:

- **Path traversal and unsafe paths**: a crafted file name, link, junction or manifest that makes a backup or a restore read or write outside the intended folders, overwrite or delete a file it should not, or touch `.git` or the managed `.gitignored-backup/` folder.
- **Destination tampering**: a modified or planted file in the destination (manifest, lock, `backup.json`, identity files, stored copies) that makes the app delete, overwrite or leak data, or encrypt to the wrong key.
- **Encryption**: flaws in how files or keys are encrypted, stored, unlocked or exported, including the identity files and passphrase handling.
- **Network access**: any code path in which the app opens a network connection. The app is designed to make none.
- **Deletion safety**: any case where Sync mode deletes or moves aside files it should not.

Out of scope: problems that require an attacker who already has full control of your user account or your PC, loss of data caused by losing the passphrase and every copy of the key (see the README), and vulnerabilities in the operating system, WebView2 or WKWebView themselves.

## Supported versions

Only the latest release receives security fixes. Please check that the problem exists in the latest version before reporting.

| Version | Supported |
| --- | --- |
| Latest 1.x release | Yes |
| Older releases | No |

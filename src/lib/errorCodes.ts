// The `failed` error codes of the backend that have their own UI text
// (`errorCode.<code>` in the catalog; other codes show the backend message).

export const ERROR_CODES = [
  "wrong_passphrase",
  "weak_passphrase",
  "recipient_mismatch",
  "encryption_not_set_up",
  "keychain",
  "identity",
  "scan",
  "open_backup",
  "restore_plan",
  "lock_busy",
  "destination",
  "autostart",
  "export",
  "import",
  "config",
  "setting_not_saved",
] as const;

//! Account vault autofill action domain contract.

/// Credential injection mode triggered from the vault UI or shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutofillAction {
    /// Paste username -> Tab -> paste password (-> optional Enter).
    FullSequence,
    /// Paste only the username.
    UsernameOnly,
    /// Paste only the password (e.g. two-step login flows / `Shift+Enter`).
    PasswordOnly,
}

/// Vault field selected by an explicit confidential copy action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultCopyField {
    Username,
    Password,
    Totp,
}

---
"architect-accounts" = "patch"
---

Fixed an account asking for a new sign-in when another window or app on the device had just renewed its session, or when a renewal's answer was lost on the way: `Accounts` asks about the session the store holds now, and `Issuer::refresh` asks once more.

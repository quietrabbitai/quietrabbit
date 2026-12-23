//! items.id=939: Web Search (decisions.id=1007). QR drafts a search, the user sees
//! the exact text and approves it, and QR opens it in DuckDuckGo in the system
//! browser. QR reads and stores no results.

pub mod address;
pub mod approval;
pub mod check;
pub mod detect;
pub mod intent;
#[cfg(test)]
mod measure;
pub mod open;

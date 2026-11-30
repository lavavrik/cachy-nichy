pub mod check;
pub mod handle;
pub mod info;
pub use check::{Update, compute, sync_temp};
pub use handle::{ConfPaths, libalpm_version, open};
pub use info::{
    PkgInfo, dep_satisfied, file_owner, installed_at_least, is_installed, is_kernel, local_info,
    optional_only, orphans, removal_set,
};

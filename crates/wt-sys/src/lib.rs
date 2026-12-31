pub mod apfs;
pub mod deps;
pub mod disk;
pub mod docker;
pub mod git;

pub use apfs::{
    CloneOutcome, clone_path, clone_trusted_files, exclude_from_time_machine,
    resolve_workspace_root, same_volume,
};
pub use deps::{
    DependencyTarget, DetectedPackageManager, ProvisionOutcome, compute_dep_cache_key,
    compute_workspace_provision_digest, default_build_cache_root, default_dep_cache_root,
    dependency_targets_with_adapters, detect_package_manager, detect_repo_recipe,
    prepare_build_cache_env, provision_deps, provision_deps_with_outcome, prune_dep_cache,
};
pub use disk::{DiskEntry, DiskReport, analyze_disk_usage};
pub use docker::{
    compose_down, compose_project_name, resolve_compose_project, write_compose_override,
};
pub use git::{
    GitWorktreeEntry, archive_branch_ref, configure_worktree_git, delete_branch,
    ensure_info_exclude, format_branch_name, git_common_dir, git_dir, git_version,
    has_dirty_submodules, has_unique_commits_beyond, has_unpushed_commits, is_dirty,
    is_linked_worktree, list_ignored_untracked_files, repo_root, supports_relative_worktrees,
    validate_sparse_dirs, worktree_add, worktree_add_sparse, worktree_list_porcelain,
    worktree_prune, worktree_remove,
};

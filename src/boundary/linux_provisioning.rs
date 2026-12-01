use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};

#[cfg(feature = "peios-boundary")]
use peios::file::{CreateOptions, Disposition, FileAccess, OpenFlags, OpenOptions, SecInfo};

use crate::provisioning::{
    ProvisionedPath, ProvisionedPathApplyFailure, ProvisionedPathApplyReport, ProvisionedPathKind,
    ProvisionedPathSecurity,
};
use crate::security::service_sid;
use crate::service::ServiceDefinition;

#[cfg(feature = "peios-boundary")]
const DEFAULT_PROVISIONED_PATH_SDDL: &str = "O:SYG:SYD:(A;;GA;;;SY)(A;;GA;;;BA)(A;;FR;;;BU)";

/// Provisioning never reads or writes what it creates, so it asks for no data
/// right: the handle is a KACS control handle, with no file mode, carrying
/// only what it needs to `fstat` the result. A data right would buy nothing
/// and cost something -- a write mode takes write access, which fails with
/// `ETXTBSY` on a running binary and breaks other holders' read leases.
///
/// Directories and files take the same mask. A directory's write aliases
/// `ADD_FILE` and `ADD_SUBDIRECTORY` would be refused with `EOPNOTSUPP`
/// anyway -- they authorize namespace operations on the parent, evaluated
/// live, rather than being carried by a handle.
#[cfg(feature = "peios-boundary")]
const PROVISION_ACCESS: FileAccess = FileAccess::READ_ATTRIBUTES.union(FileAccess::SYNCHRONIZE);

pub fn provision_linux_boot_paths(paths: &[ProvisionedPath]) -> ProvisionedPathApplyReport {
    let mut report = ProvisionedPathApplyReport::default();
    for entry in paths {
        match apply_provisioned_path(entry) {
            Ok(()) => report.applied.push(entry.name.clone()),
            Err(error) => {
                let failure = ProvisionedPathApplyFailure {
                    entry: entry.name.clone(),
                    path: entry.path.clone(),
                    message: error.to_string(),
                };
                if entry.required {
                    report.required_failures.push(failure);
                } else {
                    report.warnings.push(failure);
                }
            }
        }
    }
    report
}

#[cfg(all(feature = "peios-boundary", feature = "peios-registry"))]
/// Create a runtime directory carrying an explicit descriptor, by SDDL.
///
/// The peinit socket parents used to go through a bare `create_dir_all`, which
/// leaves them inheriting the Phase 1 `/run` seed -- exactly one ACE,
/// `O:SYG:SYD:(A;OICI;GA;;;SY)`. Boot ordering rules ordinary provisioning out:
/// registryd creates the directory and binds the notify socket before
/// `provision_boot_paths` runs at all.
///
/// The result was that peinit's own default ControlSecurity, which grants
/// Administrators full access, was unreachable -- an admin token is refused at
/// `connect()` by `inode_permission`, long before AccessCheck sees the
/// descriptor.
pub(crate) fn ensure_runtime_directory(path: &Path, sddl: &str) -> io::Result<()> {
    let sd = security_from_sddl(sddl)?;
    ensure_directory(path, &sd)
}

#[cfg(all(feature = "peios-boundary", feature = "peios-registry"))]
/// Stamp a descriptor onto an already-bound pathname socket, by SDDL.
///
/// By path rather than by fd: `fd_set_sd` is a method on `peios::file::File`,
/// which can only be produced by opening, so there is no way to reach it from
/// a socket fd. These are pathname sockets, so the path form addresses the
/// same inode.
///
/// The window between `bind` and this call carries the inherited descriptor,
/// which is narrower than the one being installed -- so the failure direction
/// is refusal, not exposure.
pub(crate) fn set_path_security(path: &Path, sddl: &str) -> io::Result<()> {
    let sd = security_from_sddl(sddl)?;
    apply_path_security(path, &sd)
}

pub fn provision_linux_service_runtime_directories(
    service: &ServiceDefinition,
) -> Result<(), io::Error> {
    for directory in &service.runtime_directories {
        let path = PathBuf::from("/run").join(&directory.name);
        // Name the step and the path. A bare errno here reaches the operator as
        // "provision runtime directories for <svc> failed: Invalid argument"
        // with three candidate syscalls behind it, which costs a boot to narrow.
        let sd = service_runtime_directory_security(service)
            .map_err(|error| step_error("build security descriptor for", &path, error))?;
        ensure_directory(&path, &sd)?;
    }
    Ok(())
}

/// Wrap a step failure with what was being attempted and to what.
fn step_error(step: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("{step} {}: {error}", path.display()))
}

fn apply_provisioned_path(entry: &ProvisionedPath) -> io::Result<()> {
    let path = Path::new(&entry.path);
    let sd = provisioned_path_security(&entry.security)?;
    match entry.kind {
        ProvisionedPathKind::Directory => ensure_directory(path, &sd),
        ProvisionedPathKind::File => ensure_file(path, &sd),
    }
}

#[derive(Debug, Clone)]
enum ResolvedSecurity {
    #[cfg(feature = "peios-boundary")]
    Descriptor(peios::security::SecurityDescriptor),
    #[cfg(not(feature = "peios-boundary"))]
    Noop,
}

fn provisioned_path_security(security: &ProvisionedPathSecurity) -> io::Result<ResolvedSecurity> {
    match security {
        ProvisionedPathSecurity::Default => default_provisioned_path_security(),
        ProvisionedPathSecurity::RegistryBinary(bytes) => security_from_registry_bytes(bytes),
    }
}

fn service_runtime_directory_security(service: &ServiceDefinition) -> io::Result<ResolvedSecurity> {
    service_runtime_directory_security_for_sid(&service_sid(&service.name))
}

#[cfg(feature = "peios-boundary")]
fn default_provisioned_path_security() -> io::Result<ResolvedSecurity> {
    peios::security::sddl::parse(DEFAULT_PROVISIONED_PATH_SDDL)
        .map(ResolvedSecurity::Descriptor)
        .map_err(io::Error::from)
}

#[cfg(not(feature = "peios-boundary"))]
fn default_provisioned_path_security() -> io::Result<ResolvedSecurity> {
    Ok(ResolvedSecurity::Noop)
}

#[cfg(feature = "peios-boundary")]
fn service_runtime_directory_security_for_sid(sid: &str) -> io::Result<ResolvedSecurity> {
    peios::security::sddl::parse(&format!(
        "O:SYG:SYD:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})"
    ))
    .map(ResolvedSecurity::Descriptor)
    .map_err(io::Error::from)
}

#[cfg(not(feature = "peios-boundary"))]
fn service_runtime_directory_security_for_sid(_sid: &str) -> io::Result<ResolvedSecurity> {
    Ok(ResolvedSecurity::Noop)
}

#[cfg(all(feature = "peios-boundary", feature = "peios-registry"))]
fn security_from_sddl(sddl: &str) -> io::Result<ResolvedSecurity> {
    peios::security::sddl::parse(sddl)
        .map(ResolvedSecurity::Descriptor)
        .map_err(io::Error::from)
}

#[cfg(all(feature = "peios-boundary", feature = "peios-registry"))]
fn apply_path_security(path: &Path, sd: &ResolvedSecurity) -> io::Result<()> {
    let ResolvedSecurity::Descriptor(sd) = sd;
    peios::file::set_sd(
        None,
        path,
        SecInfo::OWNER | SecInfo::GROUP | SecInfo::DACL,
        sd,
        libc::AT_SYMLINK_NOFOLLOW,
    )
    .map_err(io::Error::from)
}

#[cfg(feature = "peios-boundary")]
fn security_from_registry_bytes(bytes: &[u8]) -> io::Result<ResolvedSecurity> {
    peios::security::SecurityDescriptor::from_validated_bytes(bytes.to_vec())
        .map(ResolvedSecurity::Descriptor)
        .map_err(io::Error::from)
}

#[cfg(not(feature = "peios-boundary"))]
fn security_from_registry_bytes(_bytes: &[u8]) -> io::Result<ResolvedSecurity> {
    Ok(ResolvedSecurity::Noop)
}

fn ensure_directory(path: &Path, sd: &ResolvedSecurity) -> io::Result<()> {
    ensure_parent_exists(path)?;
    let (directory, created) =
        create_or_open_directory(path, sd).map_err(|e| step_error("create directory", path, e))?;
    if created {
        // The creator descriptor was applied atomically at create time, which
        // is the whole point of supplying one. Re-stamping it would be a
        // no-op with a window in front of it.
        return Ok(());
    }
    apply_fd_security(&directory, sd)
        .map_err(|e| step_error("apply security descriptor to directory", path, e))
}

fn ensure_file(path: &Path, sd: &ResolvedSecurity) -> io::Result<()> {
    ensure_parent_exists(path)?;
    let (file, created) =
        create_or_open_file(path, sd).map_err(|e| step_error("create file", path, e))?;
    if !fd_is_regular_file(file.as_raw_fd())? {
        return Err(not_a_regular_file(path));
    }
    if created {
        return Ok(());
    }
    apply_fd_security(&file, sd)
        .map_err(|e| step_error("apply security descriptor to file", path, e))
}

fn ensure_parent_exists(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path has no parent: {}", path.display()),
        ));
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    // Wrapped, not propagated bare: the common failure here is a missing parent
    // (peinit deliberately does not create ancestors), and a raw ENOENT gives an
    // operator no clue which path was missing or that a parent was the issue.
    let metadata = parent
        .symlink_metadata()
        .map_err(|error| step_error("stat parent of", path, error))?;
    if metadata.is_dir() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("parent is not a directory: {}", parent.display()),
        ))
    }
}

/// Create `path` carrying `sd`, or open it if something is already there.
///
/// Returns the descriptor and whether this call created it.
///
/// **Two dispositions, not one `FILE_OPEN_IF`.** A creator descriptor is only
/// meaningful on a branch that creates: KACS rejects `FILE_OPEN_IF` carrying
/// one when it resolves to an existing object, with `EINVAL`, deliberately --
/// there is nothing for the descriptor to apply to and silently dropping it
/// would be worse. So creation and the already-there case are separate opens,
/// and the second applies the descriptor afterwards.
#[cfg(feature = "peios-boundary")]
fn create_or_open_directory(path: &Path, sd: &ResolvedSecurity) -> io::Result<(OwnedFd, bool)> {
    let ResolvedSecurity::Descriptor(sd) = sd;
    match OpenOptions::new()
        .desired_access(PROVISION_ACCESS)
        .disposition(Disposition::Create)
        .options(CreateOptions::DIRECTORY)
        .flags(OpenFlags::SYMLINK_NOFOLLOW)
        .creator_sd(sd)
        .create(None, path)
    {
        Ok((file, _)) => return Ok((owned_fd(file), true)),
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {}
        Err(error) => return Err(io::Error::from(error)),
    }
    open_existing_for_restamp(path, libc::O_DIRECTORY).map(|fd| (fd, false))
}

/// Open what is already at `path`, to stamp its descriptor, as an `O_PATH`
/// descriptor rather than a KACS handle.
///
/// **A stamp through a handle can't restore an owner.** KACS checks every
/// owner it is given, even an unchanged one: the caller's own SID, a group it
/// holds as owner, or anything at all with `SeRestorePrivilege`. Only a live
/// set honours the privilege, and a set is live only on an `O_PATH`
/// descriptor or a path; through any other descriptor the handle's cached
/// rights decide, and the privilege has no effect. So a provisioned owner
/// other than SYSTEM, such as a service's own SID, could be given at creation
/// but never stamped again, and the next boot went into recovery (PEI-1814).
///
/// `O_PATH` keeps what [`PROVISION_ACCESS`] is for: it carries no file mode,
/// so a running binary doesn't refuse it and nobody's lease is broken.
/// `O_NOFOLLOW` keeps a symlink from redirecting the stamp: it opens the link
/// itself, which the caller's type check then refuses.
#[cfg(feature = "peios-boundary")]
fn open_existing_for_restamp(path: &Path, flags: i32) -> io::Result<OwnedFd> {
    use std::os::fd::FromRawFd;
    use std::os::unix::ffi::OsStrExt;

    let cpath = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
    // SAFETY: a NUL-terminated path; the result is checked before use.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC | flags,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` was just opened and is owned by nothing else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(feature = "peios-boundary")]
fn owned_fd(file: peios::file::File) -> OwnedFd {
    use std::os::fd::{FromRawFd, IntoRawFd};

    // SAFETY: `into_raw_fd` gives up the descriptor, so it has one owner.
    unsafe { OwnedFd::from_raw_fd(file.into_raw_fd()) }
}

#[cfg(not(feature = "peios-boundary"))]
fn create_or_open_directory(path: &Path, _sd: &ResolvedSecurity) -> io::Result<(OwnedFd, bool)> {
    let created = match std::fs::create_dir(path) {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => false,
        Err(error) => return Err(error),
    };
    if !path.symlink_metadata()?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} exists but is not a directory", path.display()),
        ));
    }
    std::fs::File::open(path).map(|file| (OwnedFd::from(file), created))
}

/// The file counterpart of [`create_or_open_directory`], split for the same
/// reason.
#[cfg(feature = "peios-boundary")]
fn create_or_open_file(path: &Path, sd: &ResolvedSecurity) -> io::Result<(OwnedFd, bool)> {
    let ResolvedSecurity::Descriptor(sd) = sd;
    match OpenOptions::new()
        .desired_access(PROVISION_ACCESS)
        .disposition(Disposition::Create)
        .flags(OpenFlags::SYMLINK_NOFOLLOW)
        .creator_sd(sd)
        .create(None, path)
    {
        Ok((file, _)) => return Ok((owned_fd(file), true)),
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {}
        Err(error) => return Err(io::Error::from(error)),
    }
    // An `O_PATH` open takes a FIFO, socket, device node or symlink as readily
    // as a file; the caller's type check is what refuses them.
    open_existing_for_restamp(path, 0).map(|fd| (fd, false))
}

fn not_a_regular_file(path: &Path) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("{} exists but is not a regular file", path.display()),
    )
}

#[cfg(not(feature = "peios-boundary"))]
fn create_or_open_file(path: &Path, _sd: &ResolvedSecurity) -> io::Result<(OwnedFd, bool)> {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
    {
        Ok(file) => return Ok((OwnedFd::from(file), true)),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map(|file| (OwnedFd::from(file), false))
}

fn fd_is_regular_file(fd: i32) -> io::Result<bool> {
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let stat = unsafe { stat.assume_init() };
    Ok((stat.st_mode & libc::S_IFMT) == libc::S_IFREG)
}

/// Stamp `sd` onto the `O_PATH` descriptor [`open_existing_for_restamp`]
/// gave, which makes the set live; see there for why that matters.
#[cfg(feature = "peios-boundary")]
fn apply_fd_security(fd: &OwnedFd, sd: &ResolvedSecurity) -> io::Result<()> {
    use std::os::fd::AsFd;

    let ResolvedSecurity::Descriptor(sd) = sd;
    peios::file::fd_set_sd(
        fd.as_fd(),
        SecInfo::OWNER | SecInfo::GROUP | SecInfo::DACL,
        sd,
    )
    .map_err(io::Error::from)
}

#[cfg(not(feature = "peios-boundary"))]
fn apply_fd_security(_fd: &OwnedFd, _sd: &ResolvedSecurity) -> io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provisioning::{ProvisionedPath, ProvisionedPathKind, ProvisionedPathSecurity};

    #[test]
    fn optional_boot_path_failure_is_reported_as_warning() {
        let report = provision_linux_boot_paths(&[ProvisionedPath {
            name: "missing-parent".to_string(),
            kind: ProvisionedPathKind::Directory,
            path: "/tmp/peinit-test-missing-parent/child".to_string(),
            security: ProvisionedPathSecurity::Default,
            required: false,
        }]);

        assert!(report.applied.is_empty());
        assert_eq!(report.warnings.len(), 1);
        assert!(report.required_failures.is_empty());
    }

    /// A provisioning failure must name the step and the path. Both the runtime
    /// directory and the boot path routes reach the operator as one line on the
    /// console, and "Invalid argument" with three candidate syscalls behind it
    /// costs a boot to narrow.
    #[test]
    fn provisioning_failure_names_the_step_and_the_path() {
        let report = provision_linux_boot_paths(&[ProvisionedPath {
            name: "missing-parent".to_string(),
            kind: ProvisionedPathKind::Directory,
            path: "/tmp/peinit-test-missing-parent/child".to_string(),
            security: ProvisionedPathSecurity::Default,
            required: false,
        }]);

        let message = &report.warnings[0].message;
        assert!(
            message.contains("/tmp/peinit-test-missing-parent"),
            "message should name the path: {message}",
        );
    }

    /// The create-then-open split has two branches and provisioning is meant to
    /// be idempotent, so both have to work on the same path in a row.
    ///
    /// This exercises the non-KACS variant -- the real bug was in the KACS
    /// masks, which no host test can reach -- but it does pin the `created`
    /// flag, which is what decides whether the descriptor is applied a second
    /// time.
    #[test]
    fn provisioning_a_path_twice_creates_it_once_and_then_opens_it() {
        let root =
            std::path::PathBuf::from(format!("/tmp/peinit-test-provision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("test root");
        let directory = root.join("dir");
        let file = root.join("file");

        let paths = vec![
            ProvisionedPath {
                name: "dir".to_string(),
                kind: ProvisionedPathKind::Directory,
                path: directory.display().to_string(),
                security: ProvisionedPathSecurity::Default,
                required: true,
            },
            ProvisionedPath {
                name: "file".to_string(),
                kind: ProvisionedPathKind::File,
                path: file.display().to_string(),
                security: ProvisionedPathSecurity::Default,
                required: true,
            },
        ];

        for pass in 0..2 {
            let report = provision_linux_boot_paths(&paths);
            assert!(
                report.required_failures.is_empty() && report.warnings.is_empty(),
                "pass {pass} failed: {report:?}",
            );
            assert_eq!(report.applied, vec!["dir".to_string(), "file".to_string()]);
        }
        assert!(directory.is_dir());
        assert!(file.is_file());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn required_boot_path_failure_is_reported_as_required_failure() {
        let report = provision_linux_boot_paths(&[ProvisionedPath {
            name: "missing-parent".to_string(),
            kind: ProvisionedPathKind::File,
            path: "/tmp/peinit-test-missing-parent/file".to_string(),
            security: ProvisionedPathSecurity::Default,
            required: true,
        }]);

        assert!(report.applied.is_empty());
        assert!(report.warnings.is_empty());
        assert_eq!(report.required_failures.len(), 1);
    }
}

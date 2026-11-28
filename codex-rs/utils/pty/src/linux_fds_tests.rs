//! Child-visible descriptor inheritance, fallback compatibility, and launch errors.

use std::io;
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::fd::FromRawFd;
use std::os::fd::OwnedFd;
use std::os::unix::process::CommandExt;
use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Output;
use std::process::Stdio;

use anyhow::Context;
use pretty_assertions::assert_eq;

// Called only from pre_exec: reject one syscall in the child without changing
// the test runner's permissions or allocating memory after fork.
fn deny_syscall(syscall_number: libc::c_long) -> io::Result<()> {
    let mut filter = [
        libc::sock_filter {
            code: (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as _,
            jt: 0,
            jf: 0,
            k: std::mem::offset_of!(libc::seccomp_data, nr) as _,
        },
        libc::sock_filter {
            code: (libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K) as _,
            jt: 0,
            jf: 1,
            k: syscall_number as _,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as _,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        },
        libc::sock_filter {
            code: (libc::BPF_RET | libc::BPF_K) as _,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        },
    ];
    let program = libc::sock_fprog {
        len: filter.len() as _,
        filter: filter.as_mut_ptr(),
    };
    // SAFETY: The kernel copies the stack-owned filter before prctl returns.
    unsafe {
        if libc::prctl(
            libc::PR_SET_NO_NEW_PRIVS,
            1_usize,
            0_usize,
            0_usize,
            0_usize,
        ) == -1
            || libc::prctl(
                libc::PR_SET_SECCOMP,
                libc::SECCOMP_MODE_FILTER as usize,
                &raw const program,
                0_usize,
                0_usize,
            ) == -1
        {
            return Err(io::Error::last_os_error());
        }
        // Qualify failure injection. Invalid arguments make the probe harmless
        // for close_range and getdents64 even if the filter is ineffective.
        if libc::syscall(syscall_number, -1_isize, 0_usize, 0_usize) != -1
            || io::Error::last_os_error().raw_os_error() != Some(libc::EPERM)
        {
            return Err(io::Error::from_raw_os_error(libc::EIO));
        }
    }
    Ok(())
}

fn output_with_input(command: &mut Command) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(b"stdio payload\n")?;
    child.wait_with_output()
}

#[test]
fn cleanup_fallback_preserves_exec_failure_reporting() -> anyhow::Result<()> {
    let temporary = tempfile::tempdir()?;
    let mut command = Command::new(temporary.path().join("does-not-exist"));
    // SAFETY: The hook uses only stack storage and fork-safe syscalls in the child.
    unsafe {
        command.pre_exec(|| {
            deny_syscall(libc::SYS_close_range)?;
            crate::pty::close_inherited_fds_except(&[]);
            Ok(())
        });
    }
    let error = match command.spawn() {
        Err(error) => error,
        Ok(mut child) => {
            child.wait()?;
            anyhow::bail!("exec failure reported as success");
        }
    };
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    Ok(())
}

#[tokio::test]
async fn cleanup_failures_do_not_prevent_explicit_launch() -> anyhow::Result<()> {
    let mut command = crate::Command::new("/bin/sh");
    command
        .args(["-c", "exit 42"])
        .descriptor_policy(crate::DescriptorPolicy::Explicit);
    // SAFETY: The hook only installs child-local syscall filters using stack
    // storage. Command::spawn registers its real cleanup hook after this hook.
    unsafe {
        command.inner.pre_exec(|| {
            deny_syscall(libc::SYS_close_range)?;
            deny_syscall(libc::SYS_getdents64)
        });
    }
    assert_eq!(
        command.spawn()?.wait().await?,
        ExitStatus::from_raw(/*raw*/ 42 << 8)
    );
    Ok(())
}

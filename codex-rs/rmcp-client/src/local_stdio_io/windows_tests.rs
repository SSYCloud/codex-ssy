//! Checks the access rights of the synchronous pipe endpoint inherited by a helper.

#![cfg(test)]

use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr;

use windows_sys::Win32::System::Pipes::GetNamedPipeHandleStateW;

use super::Direction;
use super::PipeSecurity;
use super::connected_pipe;

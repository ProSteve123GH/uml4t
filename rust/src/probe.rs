//! Hidden transport diagnostics: `__tcp-echo`, `__unix-echo`, `__gpu-probe`.
//!
//! These are developer probes for the GPU-transport work: the echo servers
//! measure guest->host round-trip latency (TCP through gvproxy NAT, UNIX
//! through hostfs) and the GPU probe checks whether Termux SELinux lets us
//! open `/dev/mali0` and issue the kbase VERSION_CHECK ioctl.

use std::ffi::{c_int, c_ulong, CString};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::Path;

// libc FFI (std links libc already; no libc crate), same approach as runtime.rs.
// aarch64 bionic: `open` and `ioctl` are variadic, O_CLOEXEC is 0o2000000.
mod ffi {
    use std::ffi::{c_char, c_int, c_ulong};

    extern "C" {
        pub fn open(path: *const c_char, flags: c_int, ...) -> c_int;
        pub fn close(fd: c_int) -> c_int;
        pub fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    }
}

const O_RDWR: c_int = 2;
const O_CLOEXEC: c_int = 0o2000000;
const ENOTTY: i32 = 25;

const MALI: &str = "/dev/mali0";
const DMA_HEAP: [&str; 2] = ["/dev/dma_heap/system", "/dev/dma_heap/system-uncached"];

// ---------------------------------------------------------------------------
// echo servers
// ---------------------------------------------------------------------------

/// `__tcp-echo <port>`: echo TCP bytes on 127.0.0.1:<port> until killed.
pub fn tcp_echo_main(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("usage: uml4t __tcp-echo <port>");
        return 2;
    }
    let port: u16 = match args[0].parse() {
        Ok(p) => p,
        Err(_) => {
            eprintln!("invalid port: {}", args[0]);
            return 2;
        }
    };
    let listener = match TcpListener::bind(("127.0.0.1", port)) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on 127.0.0.1:{port}: {e}");
            return 1;
        }
    };
    println!("ready {port}");
    let _ = std::io::stdout().flush();
    serve_tcp(listener, None);
    0
}

/// `__unix-echo <path>`: echo bytes on a UNIX stream socket at <path>.
pub fn unix_echo_main(args: &[String]) -> i32 {
    if args.is_empty() {
        eprintln!("usage: uml4t __unix-echo <path>");
        return 2;
    }
    let path = Path::new(&args[0]);
    // A stale socket from an earlier run would make bind fail with EADDRINUSE.
    let _ = std::fs::remove_file(path);
    let listener = match UnixListener::bind(path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on {}: {e}", path.display());
            return 1;
        }
    };
    println!("ready {}", path.display());
    let _ = std::io::stdout().flush();
    serve_unix(listener, None);
    0
}

/// Accept and echo connections one at a time, forever or until `max` is hit.
fn serve_tcp(listener: TcpListener, max: Option<usize>) {
    let mut served = 0usize;
    for conn in listener.incoming() {
        let mut stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = echo_stream(&mut stream);
        served += 1;
        if max.is_some_and(|m| served >= m) {
            return;
        }
    }
}

fn serve_unix(listener: UnixListener, max: Option<usize>) {
    let mut served = 0usize;
    for conn in listener.incoming() {
        let mut stream = match conn {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = echo_stream(&mut stream);
        served += 1;
        if max.is_some_and(|m| served >= m) {
            return;
        }
    }
}

/// Echo every byte back to the sender until EOF, then close.
fn echo_stream<S: Read + Write>(stream: &mut S) -> std::io::Result<()> {
    let mut buf = [0u8; 8192];
    loop {
        let n = match stream.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        stream.write_all(&buf[..n])?;
        stream.flush()?;
    }
}

// ---------------------------------------------------------------------------
// GPU probe
// ---------------------------------------------------------------------------

/// kbase VERSION_CHECK payload: `{ u16 major; u16 minor; u16 padding[2]; }`.
#[repr(C)]
#[derive(Default)]
struct VersionCheck {
    major: u16,
    minor: u16,
    padding: [u16; 2],
}

const IOC_NRBITS: c_ulong = 8;
const IOC_TYPEBITS: c_ulong = 8;
const IOC_SIZEBITS: c_ulong = 14;
const IOC_NRSHIFT: c_ulong = 0;
const IOC_TYPESHIFT: c_ulong = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: c_ulong = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: c_ulong = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: c_ulong = 1;
const IOC_READ: c_ulong = 2;
const KBASE_IOCTL_TYPE: c_ulong = 0x80;

const fn ioc(dir: c_ulong, ty: c_ulong, nr: c_ulong, size: c_ulong) -> c_ulong {
    (dir << IOC_DIRSHIFT) | (ty << IOC_TYPESHIFT) | (nr << IOC_NRSHIFT) | (size << IOC_SIZESHIFT)
}

const fn iow(ty: c_ulong, nr: c_ulong, size: c_ulong) -> c_ulong {
    ioc(IOC_WRITE, ty, nr, size)
}

const fn iowr(ty: c_ulong, nr: c_ulong, size: c_ulong) -> c_ulong {
    ioc(IOC_WRITE | IOC_READ, ty, nr, size)
}

const VERSION_CHECK_8: c_ulong = iow(KBASE_IOCTL_TYPE, 0, 8); // 0x40080080
const VERSION_CHECK_8_RW: c_ulong = iowr(KBASE_IOCTL_TYPE, 0, 8); // 0xC0080080
const VERSION_CHECK_4: c_ulong = iow(KBASE_IOCTL_TYPE, 0, 4); // 0x40040080

fn open_dev(path: &str) -> Result<c_int, i32> {
    let c = CString::new(path).unwrap();
    let fd = unsafe { ffi::open(c.as_ptr(), O_RDWR | O_CLOEXEC) };
    if fd < 0 {
        Err(last_errno())
    } else {
        Ok(fd)
    }
}

fn last_errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

fn errno_name(e: i32) -> &'static str {
    match e {
        1 => "EPERM",
        2 => "ENOENT",
        5 => "EIO",
        6 => "ENXIO",
        7 => "E2BIG",
        9 => "EBADF",
        11 => "EAGAIN",
        12 => "ENOMEM",
        13 => "EACCES",
        16 => "EBUSY",
        19 => "ENODEV",
        21 => "EISDIR",
        22 => "EINVAL",
        25 => "ENOTTY",
        26 => "ETXTBSY",
        32 => "EPIPE",
        38 => "ENOSYS",
        95 => "EOPNOTSUPP",
        110 => "ETIMEDOUT",
        _ => "errno",
    }
}

fn report(label: &str, r: Result<c_int, i32>) -> Option<c_int> {
    match r {
        Ok(fd) => {
            println!("{label}: ok (fd {fd})");
            Some(fd)
        }
        Err(e) => {
            let text = std::io::Error::from_raw_os_error(e);
            let name = errno_name(e);
            if name == "errno" {
                println!("{label}: failed (errno {e}: {text})");
            } else {
                println!("{label}: failed {name} ({text})");
            }
            None
        }
    }
}

/// `__gpu-probe`: open /dev/mali0, run kbase VERSION_CHECK, probe dma-heaps.
pub fn gpu_probe_main() -> i32 {
    let mali = report(
        &format!("open {MALI} (O_RDWR|O_CLOEXEC)"),
        open_dev(MALI),
    );
    let mut version_ok = false;
    if let Some(fd) = mali {
        let mut vc = VersionCheck::default();
        // The kernel struct may be 8 bytes (padded) or 4 bytes, and the ioctl
        // direction may be _IOW or _IOWR; try the variants until one is not
        // ENOTTY.
        let variants: [(&str, c_ulong); 3] = [
            ("_IOW(0x80, 0, 8)", VERSION_CHECK_8),
            ("_IOWR(0x80, 0, 8)", VERSION_CHECK_8_RW),
            ("_IOW(0x80, 0, 4)", VERSION_CHECK_4),
        ];
        for (name, req) in variants {
            let ret = unsafe { ffi::ioctl(fd, req, &mut vc as *mut VersionCheck) };
            if ret == 0 {
                println!(
                    "VERSION_CHECK via {name} (0x{req:08X}): ok (major {}, minor {})",
                    vc.major, vc.minor
                );
                version_ok = true;
                break;
            }
            let e = last_errno();
            println!(
                "VERSION_CHECK via {name} (0x{req:08X}): {} ({})",
                errno_name(e),
                std::io::Error::from_raw_os_error(e)
            );
            if e != ENOTTY {
                break;
            }
        }
        unsafe {
            ffi::close(fd);
        }
    }
    for path in DMA_HEAP {
        if let Some(fd) = report(&format!("open {path}"), open_dev(path)) {
            unsafe {
                ffi::close(fd);
            }
        }
    }
    if mali.is_some() && version_ok {
        0
    } else {
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Shutdown, TcpStream};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;

    #[test]
    fn tcp_echo_round_trip() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || serve_tcp(listener, Some(1)));

        let mut client = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client.write_all(b"ping-tcp").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"ping-tcp");
        server.join().unwrap();
    }

    #[test]
    fn unix_echo_round_trip() {
        let path = std::env::temp_dir().join(format!("uml4t-unix-echo-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || serve_unix(listener, Some(1)));

        let mut client = UnixStream::connect(&path).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        client.write_all(b"ping-unix").unwrap();
        client.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        client.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"ping-unix");
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}

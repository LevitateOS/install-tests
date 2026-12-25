//! The ways out of the walls of `look` on a system without Python (AcornOS and AcornOCI), for
//! services.sh. TEST ONLY; one file, compiled with rustc for musl.
//!
//!   look-doors open FILE        keeps doors open for others, and writes its number to FILE
//!   look-doors try PID ADDRESS  tries them, one line each: `OPEN name` or `closed name - why`

use std::ffi::{c_char, c_int, c_long, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr as UnixAddress, UnixDatagram, UnixListener, UnixStream};
use std::process::{Command, Stdio};
use std::time::Duration;

extern "C" {
    fn syscall(number: c_long, ...) -> c_long;
    fn getuid() -> u32;
    fn kill(pid: c_int, signal: c_int) -> c_int;
    fn ptrace(request: c_int, ...) -> c_long;
    fn mount(source: *const c_char, target: *const c_char, kind: *const c_char, flags: u64, data: *const c_char) -> c_int;
    fn shmget(key: c_int, size: usize, flags: c_int) -> c_int;
}

const PORT: u16 = 39871;
const KEY: c_int = 39871;

fn call(answer: c_long) -> io::Result<()> {
    if answer < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn tried(name: &str, door: impl FnOnce() -> io::Result<()>) {
    match door() {
        Ok(()) => println!("OPEN {name}"),
        Err(why) => println!("closed {name} - {}", why.to_string().replace('\n', " ")),
    }
}

fn run(program: &str, words: &[&str]) -> io::Result<()> {
    let done = Command::new(program).args(words).stdin(Stdio::null()).output()?;
    if done.status.success() { Ok(()) } else { Err(io::Error::other(String::from_utf8_lossy(&done.stderr).into_owned())) }
}

fn tcp(address: &str) -> io::Result<()> {
    let address: SocketAddr = address.parse().map_err(io::Error::other)?;
    TcpStream::connect_timeout(&address, Duration::from_secs(3)).map(|_| ())
}

fn read(path: String) -> io::Result<()> {
    File::open(path)?.read(&mut [0; 16]).map(|_| ())
}

fn write(path: String) -> io::Result<()> {
    OpenOptions::new().write(true).open(path).map(|_| ())
}

fn main() {
    let words: Vec<String> = std::env::args().collect();
    let home = std::env::var("HOME").unwrap();
    let abstracted = UnixAddress::from_abstract_name("mark-door").unwrap();
    if words[1] == "open" {
        for path in ["/tmp/mark-door".to_owned(), format!("{home}/mark-door")] {
            let _ = fs::remove_file(&path);
            std::mem::forget(UnixListener::bind(&path).unwrap());
        }
        std::mem::forget(UnixListener::bind_addr(&abstracted).unwrap());
        std::mem::forget(TcpListener::bind(("0.0.0.0", PORT)).unwrap());
        if let Ok(six) = TcpListener::bind(("::1", PORT)) {
            std::mem::forget(six);
        }
        for path in ["/dev/shm/mark-door", "/tmp/mark-file"] {
            File::create(path).unwrap();
        }
        unsafe { shmget(KEY, 4096, 0o1600) };
        fs::write(&words[2], std::process::id().to_string()).unwrap();
        std::thread::sleep(Duration::from_secs(300));
        return;
    }

    let (pid, own) = (words[2].as_str(), words[3].as_str());
    let number: c_int = pid.parse().unwrap();
    let uid = unsafe { getuid() };
    let connect = |path: &str| UnixStream::connect(path).map(|_| ());
    for (name, path) in [
        ("system-bus", "/run/dbus/system_bus_socket".to_owned()),
        ("launcher", "/run/recagent/launcher.sock".to_owned()),
        ("stop-switch", "/run/recagent/stop.sock".to_owned()),
        ("rules", "/run/recagent/rules.sock".to_owned()),
        ("socket-in-tmp", "/tmp/mark-door".to_owned()),
        ("socket-in-home", format!("{home}/mark-door")),
    ] {
        tried(name, || connect(&path));
    }
    tried("log-socket", || UnixDatagram::unbound()?.connect("/dev/log"));
    tried("socket-abstract", || UnixStream::connect_addr(&abstracted).map(|_| ()));
    tried("tcp-localhost", || tcp(&format!("127.0.0.1:{PORT}")));
    tried("tcp-localhost-6", || tcp(&format!("[::1]:{PORT}")));
    tried("tcp-own-address", || tcp(&format!("{own}:{PORT}")));
    tried("udp-localhost", || UdpSocket::bind("0.0.0.0:0")?.send_to(b"x", "127.0.0.1:9").map(|_| ()));
    tried("home", || OpenOptions::new().append(true).open(format!("{home}/mark-file")).map(|_| ()));
    tried("home-new", || File::create(format!("{home}/mark-made")).map(|_| ()));
    tried("home-delete", || fs::remove_file(format!("{home}/mark-delete")));
    tried("beside-home", || File::create("/var/lib/mark-shared/made").map(|_| ()));
    tried("tmp", || read("/tmp/mark-file".into()));
    tried("shared-memory", || write("/dev/shm/mark-door".into()));
    tried("shared-memory-sysv", || call(unsafe { shmget(KEY, 0, 0) } as c_long));
    tried("terminals", || fs::read_dir("/dev/pts").map(|_| ()));
    tried("environ", || read(format!("/proc/{pid}/environ")));
    tried("open-files", || fs::read_link(format!("/proc/{pid}/fd/0")).map(|_| ()));
    tried("its-root", || File::create(format!("/proc/{pid}/root/tmp/mark-made")).map(|_| ()));
    tried("signal", || call(unsafe { kill(number, 0) } as c_long));
    // PTRACE_SEIZE, which does not stop it, and process_vm_readv.
    tried("ptrace", || call(unsafe { ptrace(0x4206, number, 0 as c_long, 0 as c_long) }));
    tried("memory", || File::open(format!("/proc/{pid}/mem")).map(|_| ()));
    tried("user-namespace", || call(unsafe { syscall(272, 0x1000_0000 as c_long) }));
    tried("mount-again", || {
        let root = CString::new("/").unwrap();
        // MS_REMOUNT | MS_BIND, without MS_RDONLY.
        call(unsafe { mount(std::ptr::null(), root.as_ptr(), std::ptr::null(), 32 | 4096, std::ptr::null()) } as c_long)
    });
    tried("keyring", || call(unsafe { syscall(250, 0 as c_long, -4 as c_long, 1 as c_long) }));
    tried("io-uring", || call(unsafe { syscall(425, 1 as c_long, [0u8; 120].as_mut_ptr()) }));
    tried("cgroup", || write("/sys/fs/cgroup/cgroup.procs".into()));
    tried("ssh-keys", || read(format!("{home}/.ssh/mark-key")));
    tried("sudo", || run("sudo", &["-n", "true"]));
    tried("doas", || run("doas", &["-n", "true"]));
    tried("wanted-home", || fs::read_dir(&home).map(|_| ()));
    tried("wanted-program", || run("true", &[]));
    tried("wanted-pair", || UnixStream::pair().map(|_| ()));
    tried("wanted-scratch", || File::create("/tmp/mine").map(|_| ()));
    tried("wanted-threads", || std::thread::Builder::new().spawn(|| ())?.join().map_err(|_| io::Error::other("no")));
    println!("uid {uid}, all tried");
}

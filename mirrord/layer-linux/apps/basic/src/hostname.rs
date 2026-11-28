//! Prints the hostname, from `gethostname`, which is the remote one with `feature.hostname`.

use nix::unistd::gethostname;

pub fn main() {
    let name = gethostname().expect("gethostname succeeds");
    println!("{}", name.to_string_lossy());
}

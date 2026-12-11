/// These paths will be read remotely by default when `fs.feature.mode` is set to
/// `localwithoverrides`.
pub const PATHS: [&str; 2] = [
    // Service account tokens (including projected ones, e.g. EKS/IRSA), so that the local process
    // authenticates as the target workload rather than as the developer.
    r"^/run/secrets(/|$)",
    r"^/var/run/secrets(/|$)",
];

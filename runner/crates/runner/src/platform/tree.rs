//! A process and what it started, from a process list (docs/design/windows.md
//! §4.3): Windows has no process groups the runner can signal, so "the
//! group" of a child the runner started is its tree. Pure logic, tested on
//! every OS; `windows.rs` feeds it a Toolhelp snapshot.

/// One row of a process list. `created` is the creation time in any
/// monotonic unit; `None` when it could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub created: Option<u64>,
}

/// `root` (if it is in the list) and every process below it, parents before
/// children. Windows keeps a dead parent's pid in its children's records and
/// reuses pids, so a parent link counts only when both creation times are
/// known and the parent's is earlier than the child's.
pub fn descendants(root: u32, procs: &[ProcEntry]) -> Vec<u32> {
    let Some(top) = procs.iter().find(|p| p.pid == root) else {
        return Vec::new();
    };
    let mut out = vec![top.pid];
    let mut i = 0;
    while i < out.len() {
        let parent = procs.iter().find(|p| p.pid == out[i]).copied();
        if let Some(Some(born)) = parent.map(|p| p.created) {
            for c in procs {
                let linked = c.ppid == out[i] && c.pid != c.ppid && c.created.is_some_and(|t| t > born);
                if linked && !out.contains(&c.pid) {
                    out.push(c.pid);
                }
            }
        }
        i += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(pid: u32, ppid: u32, created: Option<u64>) -> ProcEntry {
        ProcEntry { pid, ppid, created }
    }

    #[test]
    fn a_tree_is_collected_parents_first() {
        let procs = [
            e(4, 0, Some(1)),
            e(10, 4, Some(5)),
            e(11, 10, Some(6)),
            e(12, 11, Some(7)),
            e(13, 10, Some(8)),
            e(20, 4, Some(9)),
        ];
        assert_eq!(descendants(10, &procs), vec![10, 11, 13, 12]);
        assert_eq!(descendants(12, &procs), vec![12]);
        assert!(descendants(99, &procs).is_empty());
    }

    #[test]
    fn a_reused_parent_pid_is_not_a_parent() {
        // 30 died; its pid was reused by a process created after 31.
        let procs = [e(30, 1, Some(50)), e(31, 30, Some(20)), e(32, 31, Some(21))];
        assert_eq!(descendants(30, &procs), vec![30]);
        // Unknown creation times never link.
        let procs = [e(30, 1, None), e(31, 30, Some(20))];
        assert_eq!(descendants(30, &procs), vec![30]);
        let procs = [e(30, 1, Some(1)), e(31, 30, None)];
        assert_eq!(descendants(30, &procs), vec![30]);
    }

    #[test]
    fn cycles_and_self_parents_end() {
        let procs = [e(5, 5, Some(1)), e(6, 7, Some(2)), e(7, 6, Some(3))];
        assert_eq!(descendants(5, &procs), vec![5]);
        assert_eq!(descendants(6, &procs), vec![6, 7]);
    }
}

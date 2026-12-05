use std::collections::VecDeque;
use std::io::Write;
use std::sync::Mutex;

pub struct LogBus {
    max: usize,
    lines: Mutex<VecDeque<String>>,
    out: Mutex<Option<Box<dyn Write + Send>>>,
}

impl LogBus {
    pub fn new(max: usize, out: Option<Box<dyn Write + Send>>) -> Self {
        Self {
            max: if max == 0 { 2000 } else { max },
            lines: Mutex::new(VecDeque::new()),
            out: Mutex::new(out),
        }
    }

    pub fn stdout(max: usize) -> Self {
        Self::new(max, Some(Box::new(std::io::stdout())))
    }

    pub fn log(&self, tag: &str, msg: &str) {
        let line = format!("[{tag}] {msg}");
        if let Ok(mut out) = self.out.lock()
            && let Some(out) = out.as_mut()
        {
            let _ = writeln!(out, "{line}");
        }
        let mut lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        lines.push_back(line);
        while lines.len() > self.max {
            lines.pop_front();
        }
    }

    pub fn lines(&self, n: usize) -> Vec<String> {
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        let n = if n == 0 || n > lines.len() {
            lines.len()
        } else {
            n
        };
        lines.iter().skip(lines.len() - n).cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn keeps_only_latest_lines() {
        let log = LogBus::new(3, None);
        for i in 0..5 {
            log.log("hub", &format!("line {i}"));
        }
        assert_eq!(
            log.lines(10),
            ["[hub] line 2", "[hub] line 3", "[hub] line 4"]
        );
        assert_eq!(log.lines(2), ["[hub] line 3", "[hub] line 4"]);
        assert_eq!(
            log.lines(0),
            ["[hub] line 2", "[hub] line 3", "[hub] line 4"]
        );
    }

    #[test]
    fn zero_limit_defaults_to_2000() {
        let log = LogBus::new(0, None);
        for i in 0..2100 {
            log.log("x", &i.to_string());
        }
        assert_eq!(log.len(), 2000);
        assert_eq!(log.lines(1), ["[x] 2099"]);
    }

    #[test]
    fn mirrors_lines_to_writer() {
        let buf = SharedBuf::default();
        let probe = buf.clone();
        let log = LogBus::new(10, Some(Box::new(buf)));
        log.log("airplay", "hello");
        log.log("dlna", "世界");
        let text = String::from_utf8(probe.0.lock().unwrap().clone()).unwrap();
        assert_eq!(text, "[airplay] hello\n[dlna] 世界\n");
    }

    #[test]
    fn empty_state() {
        let log = LogBus::new(1, None);
        assert!(log.is_empty());
        assert!(log.lines(5).is_empty());
    }
}

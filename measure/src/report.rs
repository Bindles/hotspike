#[derive(Default)]
pub(crate) struct Report {
    pub(crate) metrics: Vec<(String, String)>,
    pub(crate) checks: Vec<(bool, String, String)>,
    pub(crate) failures: usize,
}

impl Report {
    pub(crate) fn metric(&mut self, name: impl AsRef<str>, value: impl Into<String>) {
        self.metrics.push((name.as_ref().to_string(), value.into()));
    }

    pub(crate) fn check(&mut self, name: impl AsRef<str>, ok: bool, detail: impl Into<String>) {
        if !ok {
            self.failures += 1;
        }
        let name = name.as_ref().to_string();
        let detail = detail.into();
        println!(
            "{} {name}{}",
            if ok { "PASS" } else { "FAIL" },
            if detail.is_empty() {
                String::new()
            } else {
                format!(" — {detail}")
            }
        );
        self.checks.push((ok, name, detail));
    }

    pub(crate) fn render(&self) -> String {
        let mut out = String::from("iron hot reload measurement\n\n== measurements ==\n");
        for (name, value) in &self.metrics {
            out.push_str(&format!("{name:<48} {value}\n"));
        }
        out.push_str("\n== checks ==\n");
        for (ok, name, detail) in &self.checks {
            out.push_str(&format!(
                "{:<4} {:<52} {}\n",
                if *ok { "PASS" } else { "FAIL" },
                name,
                detail
            ));
        }
        out.push_str(&format!("\n{} check(s) failed\n", self.failures));
        out
    }
}

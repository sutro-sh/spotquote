use spotquote::model::Event;
use std::{
    io::{IsTerminal, Write},
    time::Instant,
};

struct Row {
    name: String,
    status: String,
    records: u64,
    pages: u64,
    errors: u64,
    finished_at: Option<u64>,
    error: Option<String>,
}

pub struct Progress {
    rows: Vec<Row>,
    start: Instant,
    terminal: bool,
    drawn: bool,
    frame: usize,
}

impl Progress {
    pub fn new(names: Vec<String>) -> Self {
        let terminal =
            std::io::stderr().is_terminal() && std::env::var("TERM").as_deref() != Ok("dumb");
        if !terminal {
            eprintln!("Fetching {}…", names.join(", "));
        }
        Self {
            rows: names
                .into_iter()
                .map(|name| Row {
                    name,
                    status: "fetching".into(),
                    records: 0,
                    pages: 0,
                    errors: 0,
                    finished_at: None,
                    error: None,
                })
                .collect(),
            start: Instant::now(),
            terminal,
            drawn: false,
            frame: 0,
        }
    }

    pub fn observe(&mut self, event: &Event) {
        let Some(row) = self.rows.iter_mut().find(|row| row.name == event.provider) else {
            return;
        };
        match event.kind.as_str() {
            "error" => {
                row.errors += 1;
                row.error = event.data["message"].as_str().map(str::to_owned);
            }
            "retail_row" | "compute_quote" => row.records += 1,
            "provider_finished" => {
                row.status = event.data["status"].as_str().unwrap_or("partial").into();
                row.finished_at = Some(self.start.elapsed().as_secs());
            }
            kind if kind.ends_with("_page") => {
                row.pages += 1;
                row.records += ["Items", "items", "skus", "PriceList", "AttributeValues"]
                    .iter()
                    .find_map(|key| event.data[*key].as_array())
                    .map_or(0, |items| items.len() as u64);
            }
            _ => (),
        }
    }

    pub fn draw(&mut self) {
        if !self.terminal {
            return;
        }
        self.frame += 1;
        let mut output = std::io::stderr().lock();
        if self.drawn {
            let _ = write!(output, "\x1b[{}A", self.rows.len());
        }
        for row in &self.rows {
            let icon = if row.finished_at.is_some() {
                if row.status == "complete" { "✓" } else { "!" }
            } else {
                ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"][self.frame % 10]
            };
            let _ = writeln!(
                output,
                "\r\x1b[2K{icon} {:6} {:8} | {} rec | {} pg | {} err | {}s",
                row.name,
                row.status,
                row.records,
                row.pages,
                row.errors,
                row.finished_at
                    .unwrap_or_else(|| self.start.elapsed().as_secs())
            );
        }
        let _ = output.flush();
        self.drawn = true;
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        for row in &mut self.rows {
            if row.finished_at.is_none() {
                row.status = "stopped".into();
                row.finished_at = Some(self.start.elapsed().as_secs());
            }
        }
        if self.terminal {
            self.draw();
        } else {
            for row in &self.rows {
                eprintln!(
                    "{}: {} ({} records, {} pages, {} errors)",
                    row.name, row.status, row.records, row.pages, row.errors
                );
            }
        }
        for row in &self.rows {
            if let Some(reason) = &row.error {
                eprintln!("{}: {reason}", row.name);
            }
        }
    }
}

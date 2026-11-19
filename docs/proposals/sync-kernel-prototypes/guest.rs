use std::io::{self, BufRead, Write};
use std::time::{Duration, Instant};

fn main() -> io::Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "ready")?;
    out.flush()?;
    for line in io::stdin().lock().lines() {
        match line?.as_str() {
            "busy" => {
                writeln!(out, "started")?;
                out.flush()?;
                let until = Instant::now() + Duration::from_millis(220);
                let mut value = 1u64;
                while Instant::now() < until {
                    for _ in 0..100_000 {
                        value = std::hint::black_box(value.wrapping_mul(3).wrapping_add(1));
                    }
                }
                writeln!(out, "done")?;
            }
            "ping" => writeln!(out, "pong")?,
            "exit" => break,
            _ => unreachable!(),
        }
        out.flush()?;
    }
    Ok(())
}

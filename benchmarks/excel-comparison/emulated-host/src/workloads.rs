//! Worksheet calls measured in both fixtures, with the results Excel would show.
//!
//! The functions are the paired `BENCH.*` functions of the comparison
//! fixtures. Arguments are what Excel would pass for literal or range
//! arguments; each add-in's type text decides their physical form.

use crate::abi::XLERR_NUM;
use crate::marshal::Value;

pub struct Workload {
    pub name: String,
    pub function: &'static str,
    pub arguments: Vec<Value>,
    pub expected: Value,
    /// Measured by the `calls` command.
    pub calls: bool,
    /// Measured by the `threads` command.
    pub threads: bool,
}

fn text(kind: &str, length: usize) -> String {
    let unit = if kind == "ja" { '日' } else { 'a' };
    std::iter::repeat_n(unit, length).collect()
}

/// A row-major matrix of 0, 1, 2, ….
fn sequence(rows: usize, columns: usize) -> Value {
    Value::numbers(rows, columns, (0..rows * columns).map(|i| i as f64))
}

/// Cycles through the five cell kinds of a mixed range.
fn mixed(rows: usize, columns: usize) -> (Value, f64) {
    let kinds = [
        (Value::Number(1.0), 1.0),
        (Value::text("x"), 2.0),
        (Value::Boolean(true), 3.0),
        (Value::Blank, 4.0),
        (Value::Error(XLERR_NUM), 5.0),
    ];
    let cells: Vec<_> = (0..rows * columns)
        .map(|i| &kinds[i % kinds.len()])
        .collect();
    let score = cells.iter().map(|(_, score)| score).sum();
    let value = Value::Array {
        rows,
        columns,
        cells: cells.into_iter().map(|(cell, _)| cell.clone()).collect(),
    };
    (value, score)
}

pub fn all() -> Vec<Workload> {
    let mut list = Vec::new();
    let mut add = |name: String,
                   function: &'static str,
                   arguments: Vec<Value>,
                   expected: Value,
                   calls: bool,
                   threads: bool| {
        list.push(Workload {
            name,
            function,
            arguments,
            expected,
            calls,
            threads,
        });
    };
    let n = Value::Number;

    add("id".into(), "BENCH.ID", vec![n(1.5)], n(1.5), true, true);
    for (count, function) in [(2, "BENCH.SUM2"), (4, "BENCH.SUM4"), (8, "BENCH.SUM8")] {
        let arguments = (1..=count).map(|i| n(f64::from(i))).collect();
        let sum = f64::from(count * (count + 1) / 2);
        add(
            format!("sum{count}"),
            function,
            arguments,
            n(sum),
            true,
            false,
        );
    }
    add(
        "errnum".into(),
        "BENCH.ERRNUM",
        vec![n(4.0), n(2.0)],
        Value::Error(XLERR_NUM),
        true,
        false,
    );
    add(
        "cpu-10us".into(),
        "BENCH.CPU",
        vec![n(1.0), n(10.0)],
        n(1.0),
        false,
        true,
    );
    add(
        "shared".into(),
        "BENCH.SHARED",
        vec![n(2.0)],
        n(2.0),
        false,
        true,
    );

    for (kind, length) in [("ascii", 8), ("ascii", 4_096), ("ja", 4_096)] {
        add(
            format!("str-in-{kind}-{length}"),
            "BENCH.STR.IN",
            vec![Value::Text(text(kind, length))],
            n(length as f64),
            true,
            false,
        );
        add(
            format!("str-out-{kind}-{length}"),
            "BENCH.STR.OUT",
            vec![n(length as f64), Value::Boolean(kind == "ja")],
            Value::Text(text(kind, length)),
            true,
            length == 8,
        );
    }
    for (kind, length) in [("ascii", 8), ("ja", 4_096)] {
        add(
            format!("str-copy-{kind}-{length}"),
            "BENCH.STR.COPY",
            vec![Value::Text(text(kind, length))],
            Value::Text(text(kind, length)),
            true,
            false,
        );
    }

    for (rows, columns) in [(10, 10), (100, 100), (1_000, 100)] {
        let sum = (0..rows * columns).map(|i| i as f64).sum();
        add(
            format!("mat-sum-{rows}x{columns}"),
            "BENCH.MAT.SUM",
            vec![sequence(rows, columns)],
            n(sum),
            true,
            (rows, columns) == (100, 100),
        );
    }
    for (rows, columns) in [(10, 10), (100, 100)] {
        let seed = 0.5;
        add(
            format!("mat-make-{rows}x{columns}"),
            "BENCH.MAT.MAKE",
            vec![n(rows as f64), n(columns as f64), n(seed)],
            Value::numbers(rows, columns, (0..rows * columns).map(|i| seed + i as f64)),
            true,
            rows == 10,
        );
        add(
            format!("mat-copy-{rows}x{columns}"),
            "BENCH.MAT.COPY",
            vec![sequence(rows, columns)],
            sequence(rows, columns),
            true,
            false,
        );
        let (range, score) = mixed(rows, columns);
        add(
            format!("mat-mixed-{rows}x{columns}"),
            "BENCH.MAT.MIXED",
            vec![range],
            n(score),
            true,
            false,
        );
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_unique_and_each_command_has_work() {
        let list = all();
        let mut names: Vec<_> = list.iter().map(|w| &w.name).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), list.len());
        assert!(list.iter().any(|w| w.calls));
        assert!(list.iter().any(|w| w.threads));
    }

    #[test]
    fn mixed_ranges_score_each_kind() {
        let (_, score) = mixed(1, 5);
        assert_eq!(score, 15.0);
    }
}

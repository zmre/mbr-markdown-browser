//! Benchmarks for HTML generation from pulldown-cmark events.
//!
//! Measures the HTML output stage in isolation from markdown parsing,
//! and quantifies the overhead of section wrapping.

mod fixtures;

use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use mbr::html::{HtmlConfig, push_html_mbr, push_html_with_config};
use pulldown_cmark::{Event, Options, Parser};

fn collect_events(markdown: &str) -> Vec<Event<'_>> {
    Parser::new_ext(markdown, Options::all()).collect()
}

fn bench_push_html_mbr(c: &mut Criterion) {
    let mut group = c.benchmark_group("push_html_mbr");

    let cases = [
        ("small", fixtures::small_markdown()),
        ("medium", fixtures::medium_markdown()),
        ("large", fixtures::large_markdown()),
    ];

    for (name, content) in &cases {
        let events: Vec<Event<'_>> = collect_events(content);
        let event_count = events.len();

        group.throughput(Throughput::Elements(event_count as u64));
        group.bench_with_input(
            BenchmarkId::new("mbr_defaults", name),
            &events,
            |b, evts| {
                b.iter(|| {
                    let mut html = String::with_capacity(evts.len() * 64);
                    push_html_mbr(&mut html, evts.iter().cloned());
                    html
                });
            },
        );
    }

    group.finish();
}

fn bench_push_html_no_sections(c: &mut Criterion) {
    let mut group = c.benchmark_group("push_html_no_sections");

    let cases = [
        ("small", fixtures::small_markdown()),
        ("medium", fixtures::medium_markdown()),
        ("large", fixtures::large_markdown()),
    ];

    for (name, content) in &cases {
        let events: Vec<Event<'_>> = collect_events(content);
        let event_count = events.len();

        let config = HtmlConfig {
            enable_sections: false,
            ..HtmlConfig::mbr_defaults()
        };

        group.throughput(Throughput::Elements(event_count as u64));
        group.bench_with_input(BenchmarkId::new("no_sections", name), &events, |b, evts| {
            let config = config.clone();
            b.iter(|| {
                let mut html = String::with_capacity(evts.len() * 64);
                push_html_with_config(&mut html, evts.iter().cloned(), config.clone());
                html
            });
        });
    }

    group.finish();
}

/// A note holding one ```csv fence of `rows` rows (a numeric and a quoted
/// text column), so the two-pass table writer is measured against the same
/// fence written as a code block.
fn csv_fence_markdown(rows: usize) -> String {
    let mut md = String::from("# Data\n\n```csv\nid,name,amount\n");
    for i in 0..rows {
        md.push_str(&format!(
            "{i},\"Item {i}, boxed\",{}.{:02}\n",
            i * 7,
            i % 100
        ));
    }
    md.push_str("```\n");
    md
}

fn bench_data_fences(c: &mut Criterion) {
    let mut group = c.benchmark_group("data_fences");

    for rows in [100usize, 10_000] {
        let content = csv_fence_markdown(rows);
        let events: Vec<Event<'_>> = collect_events(&content);
        group.throughput(Throughput::Bytes(content.len() as u64));
        for (label, enabled) in [("table", true), ("code_block", false)] {
            let config = HtmlConfig {
                enable_data_fences: enabled,
                ..HtmlConfig::mbr_defaults()
            };
            group.bench_with_input(BenchmarkId::new(label, rows), &events, |b, evts| {
                b.iter(|| {
                    let mut html = String::with_capacity(content.len() * 3);
                    push_html_with_config(&mut html, evts.iter().cloned(), config.clone());
                    html
                });
            });
        }
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_push_html_mbr,
    bench_push_html_no_sections,
    bench_data_fences
);
criterion_main!(benches);

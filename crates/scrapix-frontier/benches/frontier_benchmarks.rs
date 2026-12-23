//! Performance benchmarks for Scrapix Frontier
//!
//! Run with: cargo bench -p scrapix-frontier
//!
//! These benchmarks measure, on the in-memory store:
//! - Admission of new and of already seen URLs
//! - Handing out the URLs to crawl, highest priority first

use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion, Throughput};
use rand::RngExt;
use scrapix_core::CrawlUrl;
use scrapix_frontier::{FrontierStore, JobRunState, MemoryFrontierStore};
use std::hint::black_box;
use std::sync::Arc;
use tokio::runtime::Runtime;

const JOB: &str = "job";
const SIZES: [usize; 3] = [1_000, 10_000, 100_000];

fn generate_crawl_urls(count: usize) -> Vec<CrawlUrl> {
    let mut rng = rand::rng();
    (0..count)
        .map(|i| {
            let url = format!("https://domain{}.example.com/page/{i}", i % 100);
            CrawlUrl::new(url, rng.random_range(0..10)).with_priority(rng.random_range(-5..15))
        })
        .collect()
}

/// A store with one running job that admitted `urls`.
async fn store_with(urls: &[CrawlUrl]) -> MemoryFrontierStore {
    let store = MemoryFrontierStore::default();
    store
        .ensure_job(JOB, "{}", None, None, JobRunState::Running)
        .await
        .unwrap();
    admit_all(&store, urls).await;
    store
}

async fn admit_all(store: &MemoryFrontierStore, urls: &[CrawlUrl]) {
    for url in urls {
        black_box(store.admit(JOB, url, usize::MAX).await.unwrap());
    }
}

fn bench_admit(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();
    let mut group = c.benchmark_group("admit");
    for size in SIZES {
        let urls = generate_crawl_urls(size);
        group.throughput(Throughput::Elements(size as u64));
        group.bench_with_input(BenchmarkId::new("new", size), &urls, |b, urls| {
            b.iter_batched(
                || rt.block_on(store_with(&[])),
                |store| {
                    rt.block_on(admit_all(&store, urls));
                    store
                },
                BatchSize::LargeInput,
            );
        });
        let store = rt.block_on(store_with(&urls));
        group.bench_with_input(BenchmarkId::new("duplicate", size), &urls, |b, urls| {
            b.iter(|| rt.block_on(admit_all(&store, urls)));
        });
    }
    group.finish();
}

fn bench_pop_ready(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();
    let mut group = c.benchmark_group("pop_ready");
    let urls = generate_crawl_urls(100_000);
    group.sample_size(20);
    group.throughput(Throughput::Elements(urls.len() as u64));
    for batch in [100, 1_000] {
        group.bench_with_input(BenchmarkId::from_parameter(batch), &batch, |b, &batch| {
            b.iter_batched(
                || rt.block_on(store_with(&urls)),
                |store| {
                    rt.block_on(async {
                        while !black_box(store.pop_ready(JOB, batch, 0).await.unwrap()).is_empty() {
                        }
                    });
                    store
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

fn bench_concurrent_admit(c: &mut Criterion) {
    let rt = Runtime::new().unwrap();
    let mut group = c.benchmark_group("concurrent_admit");
    group.sample_size(20);
    let urls = Arc::new(generate_crawl_urls(10_000));
    for tasks in [2, 4, 8] {
        group.throughput(Throughput::Elements((urls.len() * tasks) as u64));
        group.bench_with_input(BenchmarkId::from_parameter(tasks), &tasks, |b, &tasks| {
            b.iter_batched(
                || Arc::new(rt.block_on(store_with(&[]))),
                |store| {
                    rt.block_on(async {
                        let mut set = tokio::task::JoinSet::new();
                        for _ in 0..tasks {
                            let (store, urls) = (Arc::clone(&store), Arc::clone(&urls));
                            set.spawn(async move { admit_all(&store, &urls).await });
                        }
                        set.join_all().await;
                    });
                    store
                },
                BatchSize::LargeInput,
            );
        });
    }
    group.finish();
}

criterion_group!(
    benches,
    bench_admit,
    bench_pop_ready,
    bench_concurrent_admit
);
criterion_main!(benches);

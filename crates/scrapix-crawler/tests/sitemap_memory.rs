//! What a discovery holds while it waits for the files of nested indexes.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use scrapix_crawler::sitemap::DiscoveryControl;
use scrapix_crawler::{SitemapConfig, SitemapParser};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

struct Counting;

static LIVE: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every call goes to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        System.alloc(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const ENTRIES: usize = 2_000;

/// Serves `/<level>/<id>`: an index of [`ENTRIES`] files of the next level,
/// or from level 3 on, nothing for a minute.
async fn serve(mut stream: TcpStream, port: u16, files: Arc<AtomicUsize>) {
    let mut request = vec![0; 4096];
    while let Ok(read @ 1..) = stream.read(&mut request).await {
        let request = String::from_utf8_lossy(&request[..read]).into_owned();
        let path = request.split(' ').nth(1).unwrap_or_default();
        let body = match path.split('/').nth(1) {
            Some("robots.txt") => "Sitemap: /0/r".to_string(),
            Some(level @ ("0" | "1" | "2")) => {
                files.fetch_add(1, Ordering::Relaxed);
                let next = level.parse::<usize>().unwrap() + 1;
                let entries: String = (0..ENTRIES)
                    .map(|i| {
                        format!(
                            "<sitemap><loc>http://localhost:{port}/{next}{}-{i}</loc></sitemap>",
                            &path[2..]
                        )
                    })
                    .collect();
                format!("<sitemapindex>{entries}</sitemapindex>")
            }
            _ => {
                files.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_secs(60)).await;
                String::new()
            }
        };
        let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
        let _ = stream.write_all((head + &body).as_bytes()).await;
    }
}

#[tokio::test]
async fn nested_indexes_hold_little_memory() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let files = Arc::new(AtomicUsize::new(0));
    let served = files.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, port, served.clone()));
        }
    });

    let parser = SitemapParser::new(SitemapConfig {
        allow_private_ips: true, // the server listens on 127.0.0.1
        ..Default::default()
    });
    let (stop, stopped) = watch::channel(false);
    let control = DiscoveryControl {
        stop: stopped,
        files: Vec::new(),
    };
    let before = LIVE.load(Ordering::Relaxed);
    let root = format!("http://localhost:{port}/");
    let (found, held) = tokio::join!(parser.discover_with(&root, control), async {
        // The 73 indexes read at once, and the files they wait for.
        while files.load(Ordering::Relaxed) < 1 + 8 + 64 + 512 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // The least of a few looks: bodies still being read are not held.
        let mut held = usize::MAX;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            held = held.min(LIVE.load(Ordering::Relaxed).saturating_sub(before));
        }
        stop.send(true).unwrap();
        held
    });
    assert!(found.unwrap().incomplete);
    // The entries of the indexes take about 15 MB.
    println!("{} MB held", held >> 20);
    // Over 100 MB when every entry had its own future from the start.
    assert!(held < 60 << 20, "{} MB held", held >> 20);
}

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;

use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

use super::*;

struct Fixture {
    enabled: Cell<bool>,
    addresses: Vec<SocketAddr>,
    gets: Cell<usize>,
    replies: RefCell<VecDeque<Reply>>,
}

impl Fixture {
    fn new(replies: Vec<Reply>) -> Self {
        Self {
            enabled: Cell::new(true),
            addresses: vec![
                "93.184.216.34:443"
                    .parse()
                    .expect("synthetic public endpoint"),
            ],
            gets: Cell::new(0),
            replies: RefCell::new(replies.into()),
        }
    }
}

impl Transport for Fixture {
    async fn confirm(&self) -> Result<(), ImageError> {
        self.enabled.get().then_some(()).ok_or(ImageError::Revision)
    }

    async fn resolve(&self, _: &str, _: u16) -> Result<Vec<SocketAddr>, ImageError> {
        Ok(self.addresses.clone())
    }

    async fn get(&self, _: Url, _: &[SocketAddr]) -> Result<Reply, ImageError> {
        self.gets.set(self.gets.get() + 1);
        self.replies
            .borrow_mut()
            .pop_front()
            .ok_or(ImageError::Transport)
    }
}

fn synthetic() -> Resource {
    Resource {
        id: "fixture".to_owned(),
        origin: "https://images.example.test".to_owned(),
        url: "https://images.example.test/sample.png".to_owned(),
    }
}

fn png(width: u32, height: u32) -> Encoded {
    let mut bytes = Vec::new();
    PngEncoder::new(&mut bytes)
        .write_image(
            &vec![120; (width * height * 4) as usize],
            width,
            height,
            ExtendedColorType::Rgba8,
        )
        .expect("fixture PNG");
    Encoded {
        format: ImageFormat::Png,
        bytes,
    }
}

#[tokio::test]
async fn before_consent_and_after_revocation_the_transport_makes_no_request() {
    let fixture = Fixture::new(vec![Reply::Image(png(8, 8))]);
    fixture.enabled.set(false);
    assert!(matches!(
        fetch(&fixture, &synthetic()).await,
        Err(ImageError::Revision)
    ));
    assert_eq!(fixture.gets.get(), 0);
    fixture.enabled.set(true);
    let image = decode(
        fetch(&fixture, &synthetic())
            .await
            .expect("allowed fixture"),
    )
    .expect("decoded fixture");
    assert_eq!((image.width, image.height, image.rgba.len()), (8, 8, 256));
    fixture.enabled.set(false);
    assert!(matches!(
        fetch(&fixture, &synthetic()).await,
        Err(ImageError::Revision)
    ));
    assert_eq!(fixture.gets.get(), 1);
}

#[tokio::test]
async fn origin_change_and_nonpublic_resolution_stop_before_outbound_request() {
    let fixture = Fixture::new(vec![Reply::Redirect(
        "https://other.example.test/synthetic.png".to_owned(),
    )]);
    assert!(matches!(
        fetch(&fixture, &synthetic()).await,
        Err(ImageError::Destination)
    ));
    assert_eq!(fixture.gets.get(), 1);
    let mut fixture = Fixture::new(vec![]);
    fixture.addresses = vec![
        "127.0.0.1:443"
            .parse()
            .expect("synthetic rejected DNS reply"),
    ];
    assert!(matches!(
        fetch(&fixture, &synthetic()).await,
        Err(ImageError::Destination)
    ));
    assert_eq!(fixture.gets.get(), 0);
}

#[test]
fn valid_encoding_still_respects_decoded_dimensions() {
    assert!(matches!(
        decode(png(MAX_DIMENSION + 1, 1)),
        Err(ImageError::Contents)
    ));
}

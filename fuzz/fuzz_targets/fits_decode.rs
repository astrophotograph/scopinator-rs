#![no_main]

use libfuzzer_sys::fuzz_target;
use scopinator_indi::fits;

// A camera's FITS file: any bytes are an image or an error. An image holds
// exactly the samples its dimensions say.
fuzz_target!(|data: &[u8]| {
    if let Ok(image) = fits::decode(data) {
        let samples =
            image.width as usize * image.height as usize * usize::from(image.planes);
        let bytes = samples * usize::from(image.bits_per_pixel / 8);
        assert_eq!(image.pixels.len(), bytes);
    }
});

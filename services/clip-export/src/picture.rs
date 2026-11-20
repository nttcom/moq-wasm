use anyhow::{Result, ensure};
use mediapack::{
    Timestamp,
    raw_video::{RawVideoFormat, RawVideoFrame},
};

use crate::program::Rect;

/// BT.709 limited range white and the neutral chroma value.
const WHITE_LUMA: f32 = 235.0;
const NEUTRAL_CHROMA: f32 = 128.0;

/// A planar 8-bit 4:2:2 picture being composited: the Y plane, then Cb,
/// then Cr, as `RawVideoFrame` holds them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Picture {
    format: RawVideoFormat,
    planes: Vec<u8>,
}

impl Picture {
    /// The `crop` of `source`, in fractions of its size, scaled to `format`
    /// with bilinear filtering.
    pub(crate) fn placed(source: &RawVideoFrame, crop: Rect, format: RawVideoFormat) -> Self {
        let mut planes = vec![0; format.frame_len()];
        let (source_width, source_height) =
            (source.format.width as f32, source.format.height as f32);
        let window = Window {
            x: crop.x as f32 * source_width,
            y: crop.y as f32 * source_height,
            width: crop.width as f32 * source_width,
            height: crop.height as f32 * source_height,
        };
        let (luma, chroma) = planes.split_at_mut(format.width as usize * format.height as usize);
        let (cb, cr) = chroma.split_at_mut(chroma.len() / 2);
        let source_size = (source.format.width as usize, source.format.height as usize);
        let source_chroma = (
            source.format.chroma_width() as usize,
            source.format.height as usize,
        );
        let size = (format.width as usize, format.height as usize);
        let chroma_size = (format.chroma_width() as usize, format.height as usize);
        scale(source.luma(), source_size, window, luma, size);
        let chroma_window = Window {
            x: window.x / 2.0,
            width: window.width / 2.0,
            ..window
        };
        scale(source.cb(), source_chroma, chroma_window, cb, chroma_size);
        scale(source.cr(), source_chroma, chroma_window, cr, chroma_size);
        Self { format, planes }
    }

    /// Mixes `other` in with `weight` from 0 (this picture) to 1 (`other`).
    pub(crate) fn blend(&mut self, other: &Picture, weight: f32) {
        for (sample, other) in self.planes.iter_mut().zip(&other.planes) {
            *sample = mix(f32::from(*sample), f32::from(*other), weight);
        }
    }

    /// Fades towards white by `amount` from 0 (unchanged) to 1 (white).
    pub(crate) fn flash(&mut self, amount: f32) {
        let luma_len = self.luma_len();
        let (luma, chroma) = self.planes.split_at_mut(luma_len);
        for sample in luma {
            *sample = mix(f32::from(*sample), WHITE_LUMA, amount);
        }
        for sample in chroma {
            *sample = mix(f32::from(*sample), NEUTRAL_CHROMA, amount);
        }
    }

    pub(crate) fn draw(&mut self, sprite: &Sprite) {
        let width = self.format.width as usize;
        let height = self.format.height as usize;
        let chroma_width = self.format.chroma_width() as usize;
        let luma_len = self.luma_len();
        let (luma, chroma) = self.planes.split_at_mut(luma_len);
        let (cb, cr) = chroma.split_at_mut(chroma_width * height);
        for row in 0..sprite.height {
            let y = sprite.y + row;
            if y >= height {
                break;
            }
            for column in 0..sprite.width {
                let x = sprite.x + column;
                if x >= width {
                    break;
                }
                let index = row * sprite.width + column;
                let alpha = f32::from(sprite.alpha[index]) / 255.0;
                let target = &mut luma[y * width + x];
                *target = mix(f32::from(*target), f32::from(sprite.luma[index]), alpha);
            }
            for column in 0..sprite.width.div_ceil(2) {
                let x = (sprite.x / 2) + column;
                if x >= chroma_width {
                    break;
                }
                let index = row * sprite.width.div_ceil(2) + column;
                let alpha = f32::from(sprite.chroma_alpha[index]) / 255.0;
                let target = &mut cb[y * chroma_width + x];
                *target = mix(f32::from(*target), f32::from(sprite.cb[index]), alpha);
                let target = &mut cr[y * chroma_width + x];
                *target = mix(f32::from(*target), f32::from(sprite.cr[index]), alpha);
            }
        }
    }

    pub(crate) fn into_frame(self, pts: Timestamp) -> RawVideoFrame {
        RawVideoFrame {
            format: self.format,
            pts,
            data: self.planes.into(),
        }
    }

    fn luma_len(&self) -> usize {
        self.format.width as usize * self.format.height as usize
    }
}

/// A graphic drawn over every frame, converted once from the RGBA the
/// browser rendered to BT.709 limited range 4:2:2 with its alpha.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Sprite {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    luma: Vec<u8>,
    alpha: Vec<u8>,
    /// Per pair of pixels in a row, like the picture's chroma.
    cb: Vec<u8>,
    cr: Vec<u8>,
    chroma_alpha: Vec<u8>,
}

impl Sprite {
    /// `rgba` holds `width * height` straight-alpha pixels row by row; `x`
    /// must be even so the sprite's chroma pairs line up with the
    /// picture's. Fails on another length or an odd `x`.
    pub(crate) fn from_rgba(
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        rgba: &[u8],
    ) -> Result<Self> {
        ensure!(
            rgba.len() == width * height * 4 && x.is_multiple_of(2),
            "a {width}x{height} sprite at x={x} with {} bytes of RGBA",
            rgba.len()
        );
        let pixel = |row: usize, column: usize| {
            let start = (row * width + column) * 4;
            let [r, g, b, a] = [0, 1, 2, 3].map(|offset| f32::from(rgba[start + offset]) / 255.0);
            (r, g, b, a)
        };
        let chroma_width = width.div_ceil(2);
        let mut sprite = Self {
            x,
            y,
            width,
            height,
            luma: Vec::with_capacity(width * height),
            alpha: Vec::with_capacity(width * height),
            cb: Vec::with_capacity(chroma_width * height),
            cr: Vec::with_capacity(chroma_width * height),
            chroma_alpha: Vec::with_capacity(chroma_width * height),
        };
        for row in 0..height {
            for column in 0..width {
                let (r, g, b, a) = pixel(row, column);
                sprite.luma.push(to_byte(
                    16.0 + 219.0 * (0.2126 * r + 0.7152 * g + 0.0722 * b),
                ));
                sprite.alpha.push(to_byte(255.0 * a));
            }
            for pair in 0..chroma_width {
                let columns = [2 * pair, (2 * pair + 1).min(width - 1)];
                let (mut cb, mut cr, mut alpha) = (0.0, 0.0, 0.0);
                for column in columns {
                    let (r, g, b, a) = pixel(row, column);
                    cb += 128.0 + 224.0 * (-0.1146 * r - 0.3854 * g + 0.5 * b);
                    cr += 128.0 + 224.0 * (0.5 * r - 0.4542 * g - 0.0458 * b);
                    alpha += a;
                }
                sprite.cb.push(to_byte(cb / 2.0));
                sprite.cr.push(to_byte(cr / 2.0));
                sprite.chroma_alpha.push(to_byte(255.0 * alpha / 2.0));
            }
        }
        Ok(sprite)
    }
}

/// A source area in pixels of the plane it is cut from.
#[derive(Debug, Clone, Copy)]
struct Window {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

fn scale(
    source: &[u8],
    (source_width, source_height): (usize, usize),
    window: Window,
    target: &mut [u8],
    (width, height): (usize, usize),
) {
    let taps = |position: f32, limit: usize| {
        let position = position.clamp(0.0, (limit - 1) as f32);
        let low = position.floor() as usize;
        (low, (low + 1).min(limit - 1), position - low as f32)
    };
    let columns: Vec<(usize, usize, f32)> = (0..width)
        .map(|x| {
            taps(
                window.x + (x as f32 + 0.5) * window.width / width as f32 - 0.5,
                source_width,
            )
        })
        .collect();
    for y in 0..height {
        let (top, bottom, down) = taps(
            window.y + (y as f32 + 0.5) * window.height / height as f32 - 0.5,
            source_height,
        );
        let (top, bottom) = (
            &source[top * source_width..],
            &source[bottom * source_width..],
        );
        for (x, &(left, right, across)) in columns.iter().enumerate() {
            let upper = mix(f32::from(top[left]), f32::from(top[right]), across);
            let lower = mix(f32::from(bottom[left]), f32::from(bottom[right]), across);
            target[y * width + x] = mix(f32::from(upper), f32::from(lower), down);
        }
    }
}

fn mix(from: f32, to: f32, weight: f32) -> u8 {
    to_byte(from + (to - from) * weight)
}

fn to_byte(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: Rect = Rect {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    fn frame(format: RawVideoFormat, sample: impl Fn(usize) -> u8) -> RawVideoFrame {
        RawVideoFrame {
            format,
            pts: Timestamp::ZERO,
            data: (0..format.frame_len())
                .map(sample)
                .collect::<Vec<u8>>()
                .into(),
        }
    }

    #[test]
    fn placing_the_whole_frame_at_its_size_keeps_it() {
        // Arrange
        let format = RawVideoFormat::new(16, 8).unwrap();
        let source = frame(format, |index| (index * 7 % 251) as u8);

        // Act
        let picture = Picture::placed(&source, WHOLE, format);

        // Assert
        assert_eq!(picture.into_frame(Timestamp::ZERO).data, source.data);
    }

    #[test]
    fn placing_the_left_half_doubles_it() {
        // Arrange: luma columns 0..8 hold 10, columns 8..16 hold 200
        let format = RawVideoFormat::new(16, 2).unwrap();
        let source = frame(format, |index| {
            if index < 32 && index % 16 >= 8 {
                200
            } else {
                10
            }
        });
        let left = Rect {
            width: 0.5,
            ..WHOLE
        };

        // Act
        let picture = Picture::placed(&source, left, format);

        // Assert: the last column of each row also samples the column past the crop
        for row in picture.planes[..32].chunks(16) {
            assert!(row[..15].iter().all(|&sample| sample == 10), "{row:?}");
        }
    }

    #[test]
    fn blends_and_flashes_towards_their_targets() {
        // Arrange
        let format = RawVideoFormat::new(2, 1).unwrap();
        let black = Picture::placed(&frame(format, |_| 0), WHOLE, format);
        let mut picture = Picture::placed(&frame(format, |_| 100), WHOLE, format);
        let mut flashed = picture.clone();

        // Act
        picture.blend(&black, 0.5);
        flashed.flash(1.0);

        // Assert
        assert_eq!(picture.planes, [50, 50, 50, 50]);
        assert_eq!(flashed.planes, [235, 235, 128, 128]);
    }

    #[test]
    fn draws_an_opaque_white_sprite_and_skips_a_transparent_one() {
        // Arrange
        let format = RawVideoFormat::new(4, 2).unwrap();
        let mut picture = Picture::placed(&frame(format, |_| 50), WHOLE, format);
        let opaque =
            Sprite::from_rgba(2, 1, 2, 1, &[255, 255, 255, 255, 255, 255, 255, 255]).unwrap();
        let clear = Sprite::from_rgba(0, 0, 2, 1, &[255, 0, 0, 0, 255, 0, 0, 0]).unwrap();

        // Act
        picture.draw(&opaque);
        picture.draw(&clear);

        // Assert: luma row 1 columns 2 and 3, then Cb and Cr of that pair
        assert_eq!(picture.planes[..8], [50, 50, 50, 50, 50, 50, 235, 235]);
        assert_eq!(picture.planes[8..], [50, 50, 50, 128, 50, 50, 50, 128]);
    }

    #[test]
    fn rejects_a_sprite_at_an_odd_column() {
        // Act / Assert
        assert!(Sprite::from_rgba(1, 0, 1, 1, &[0; 4]).is_err());
    }
}

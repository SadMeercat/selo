use crate::linux::{block_on, file_uri_to_path, output};
use image::ImageFormat;
use selo_core::{Error, Image, Region, Result};
use std::io::Cursor;

pub fn capture(region: Region) -> Result<Image> {
    let path = block_on(screenshot()).map_err(Error::Platform)?;
    let bytes = std::fs::read(&path);
    let _ = std::fs::remove_file(&path);
    let bytes = bytes.map_err(|err| Error::Platform(err.to_string()))?;
    let full = image::load_from_memory(&bytes).map_err(|err| Error::Platform(err.to_string()))?;

    let outputs = output::outputs();
    let target = selected_output(region, &outputs).ok_or_else(|| {
        Error::Platform(format!(
            "selected Wayland display {} is no longer available",
            region.display
        ))
    })?;
    let crop = crop_rect(region, target, &outputs, (full.width(), full.height()))
        .ok_or_else(|| Error::Platform("selected region is outside the captured display".into()))?;
    let cropped = full.crop_imm(crop.x, crop.y, crop.width, crop.height);

    let mut png = Vec::new();
    cropped
        .write_to(&mut Cursor::new(&mut png), ImageFormat::Png)
        .map_err(|err| Error::Platform(err.to_string()))?;
    Ok(Image {
        width: cropped.width(),
        height: cropped.height(),
        png,
    })
}

fn selected_output(region: Region, outputs: &[output::Output]) -> Option<&output::Output> {
    match region.display_origin {
        Some((x, y)) => outputs.iter().find(|output| {
            let (output_x, output_y, _, _) = output.logical();
            (output_x - x).abs() <= 1. && (output_y - y).abs() <= 1.
        }),
        None => outputs
            .iter()
            .find(|output| output.id == region.display)
            .or_else(|| (region.display == 0).then(|| outputs.first()).flatten()),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CropRect {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

/// Converts display-local logical coordinates into the screenshot portal's image coordinates.
/// The portal may return either the selected output or a composite of the entire desktop.
fn crop_rect(
    region: Region,
    target: &output::Output,
    outputs: &[output::Output],
    image_size: (u32, u32),
) -> Option<CropRect> {
    if region.width == 0 || region.height == 0 {
        return None;
    }

    let (_, _, logical_width, logical_height) = target.logical();
    if logical_width <= 0. || logical_height <= 0. {
        return None;
    }
    let right = region.x as f64 + region.width as f64;
    let bottom = region.y as f64 + region.height as f64;
    if right > logical_width + 1. || bottom > logical_height + 1. {
        return None;
    }

    let target_aspect = logical_width / logical_height;
    let image_aspect = image_size.0 as f64 / image_size.1.max(1) as f64;
    let output_only =
        outputs.len() == 1 || (image_aspect - target_aspect).abs() <= target_aspect * 0.02;

    let (origin_x, origin_y, scale_x, scale_y) = if output_only {
        (
            0.,
            0.,
            image_size.0 as f64 / logical_width,
            image_size.1 as f64 / logical_height,
        )
    } else {
        let min_x = outputs
            .iter()
            .map(|output| output.logical().0)
            .fold(f64::INFINITY, f64::min);
        let min_y = outputs
            .iter()
            .map(|output| output.logical().1)
            .fold(f64::INFINITY, f64::min);
        let max_x = outputs
            .iter()
            .map(|output| {
                let (x, _, width, _) = output.logical();
                x + width
            })
            .fold(f64::NEG_INFINITY, f64::max);
        let max_y = outputs
            .iter()
            .map(|output| {
                let (_, y, _, height) = output.logical();
                y + height
            })
            .fold(f64::NEG_INFINITY, f64::max);
        let desktop_width = max_x - min_x;
        let desktop_height = max_y - min_y;
        if desktop_width <= 0. || desktop_height <= 0. {
            return None;
        }

        let (target_x, target_y, target_width, target_height) = target.logical();
        (
            (target_x - min_x) * image_size.0 as f64 / desktop_width,
            (target_y - min_y) * image_size.1 as f64 / desktop_height,
            target.width as f64 / target_width,
            target.height as f64 / target_height,
        )
    };

    let x = (origin_x + region.x as f64 * scale_x).round();
    let y = (origin_y + region.y as f64 * scale_y).round();
    let width = (region.width as f64 * scale_x).round();
    let height = (region.height as f64 * scale_y).round();
    if ![x, y, width, height].into_iter().all(f64::is_finite)
        || x < 0.
        || y < 0.
        || width < 1.
        || height < 1.
        || x + width > image_size.0 as f64 + 1.
        || y + height > image_size.1 as f64 + 1.
    {
        return None;
    }

    let x = x as u32;
    let y = y as u32;
    let width = (width as u32).min(image_size.0.saturating_sub(x));
    let height = (height as u32).min(image_size.1.saturating_sub(y));
    (width > 0 && height > 0).then_some(CropRect {
        x,
        y,
        width,
        height,
    })
}

async fn screenshot() -> std::result::Result<std::path::PathBuf, String> {
    use ashpd::desktop::screenshot::Screenshot;

    let connection = crate::linux::portal_connection().await?;
    let request = Screenshot::request()
        .connection(Some(connection))
        .interactive(false)
        .modal(true)
        .send()
        .await
        .map_err(|err| err.to_string())?;
    let response = request.response().map_err(|err| err.to_string())?;
    file_uri_to_path(response.uri().as_str()).ok_or_else(|| {
        format!(
            "screenshot portal returned a non-file URI: {}",
            response.uri()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn output(id: u64, x: i32, width: u32, height: u32, scale: i32) -> output::Output {
        output::Output {
            id,
            x,
            y: 0,
            width,
            height,
            scale,
        }
    }

    #[test]
    fn crops_a_region_from_a_single_scaled_output() {
        let display = output(1, 0, 1920, 1080, 2);
        let region = Region {
            x: 100,
            y: 50,
            width: 200,
            height: 100,
            display: 1,
            display_origin: Some((0., 0.)),
        };
        assert_eq!(
            crop_rect(region, &display, &[display], (1920, 1080)),
            Some(CropRect {
                x: 200,
                y: 100,
                width: 400,
                height: 200,
            })
        );
    }

    #[test]
    fn offsets_a_region_to_the_selected_output_in_a_desktop_screenshot() {
        let primary = output(1, 0, 1920, 1080, 1);
        let secondary = output(2, 1920, 1600, 900, 1);
        let region = Region {
            x: 100,
            y: 50,
            width: 200,
            height: 100,
            display: 2,
            display_origin: Some((1920., 0.)),
        };
        assert_eq!(
            crop_rect(region, &secondary, &[primary, secondary], (3520, 1080)),
            Some(CropRect {
                x: 2020,
                y: 50,
                width: 200,
                height: 100,
            })
        );
    }

    #[test]
    fn identifies_the_wayland_output_by_geometry_not_client_local_id() {
        let primary = output(1, 0, 1920, 1080, 1);
        let secondary = output(2, 1920, 1600, 900, 1);
        let region = Region {
            x: 100,
            y: 50,
            width: 200,
            height: 100,
            display: 17,
            display_origin: Some((1920., 0.)),
        };
        assert_eq!(
            selected_output(region, &[primary, secondary]).map(|output| output.id),
            Some(2)
        );
    }

    #[test]
    fn rejects_a_region_that_exceeds_the_selected_display() {
        let display = output(1, 0, 1920, 1080, 1);
        let region = Region {
            x: 1900,
            y: 0,
            width: 100,
            height: 100,
            display: 1,
            display_origin: Some((0., 0.)),
        };
        assert_eq!(crop_rect(region, &display, &[display], (1920, 1080)), None);
    }
}

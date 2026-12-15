use std::{env, fs, path::PathBuf, process};

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

const ICONS: [(&str, &str); 10] = [
    ("icp4", "icon_16x16.png"),
    ("ic11", "icon_16x16@2x.png"),
    ("icp5", "icon_32x32.png"),
    ("ic12", "icon_32x32@2x.png"),
    ("ic07", "icon_128x128.png"),
    ("ic13", "icon_128x128@2x.png"),
    ("ic08", "icon_256x256.png"),
    ("ic14", "icon_256x256@2x.png"),
    ("ic09", "icon_512x512.png"),
    ("ic10", "icon_512x512@2x.png"),
];

fn main() {
    if let Err(error) = run() {
        eprintln!("write_icns: {error}");
        process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    let iconset = PathBuf::from(args.next().ok_or("missing iconset directory")?);
    let output = PathBuf::from(args.next().ok_or("missing output file")?);
    if args.next().is_some() {
        return Err("usage: write_icns <iconset-directory> <output.icns>".into());
    }

    let mut images = Vec::with_capacity(ICONS.len());
    let mut file_length = 8usize;
    for (kind, filename) in ICONS {
        let image = fs::read(iconset.join(filename))?;
        if !image.starts_with(PNG_SIGNATURE) {
            return Err(format!("{} is not a PNG image", iconset.join(filename).display()).into());
        }
        file_length = file_length
            .checked_add(8 + image.len())
            .ok_or("icon file is too large")?;
        images.push((kind, image));
    }

    let file_length = u32::try_from(file_length).map_err(|_| "icon file is too large")?;
    let mut icns = Vec::with_capacity(file_length as usize);
    icns.extend_from_slice(b"icns");
    icns.extend_from_slice(&file_length.to_be_bytes());
    for (kind, image) in images {
        let chunk_length = u32::try_from(8 + image.len()).map_err(|_| "icon chunk is too large")?;
        icns.extend_from_slice(kind.as_bytes());
        icns.extend_from_slice(&chunk_length.to_be_bytes());
        icns.extend_from_slice(&image);
    }

    fs::write(output, icns)?;
    Ok(())
}

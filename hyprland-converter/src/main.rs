use anyhow::{Context, Result};
use clap::Parser;
use std::path::{Path, PathBuf};

#[derive(Parser, Debug)]
#[command(author, version, about, long_about = None)]
struct Args {
    /// Input file path
    #[arg(short, long)]
    input: PathBuf,

    /// Output file path
    #[arg(short, long)]
    output: PathBuf,

    /// Force overwrite existing files
    #[arg(short, long)]
    force: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    
    // Check if input file exists
    if !args.input.exists() {
        anyhow::bail!("Input file does not exist: {:?}", args.input);
    }
    
    // Check if output file already exists
    if args.output.exists() && !args.force {
        anyhow::bail!("Output file already exists: {:?}. Use --force to overwrite.", args.output);
    }
    
    let input_ext = args.input.extension().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
    let output_ext = args.output.extension().and_then(|s| s.to_str()).unwrap_or("").to_lowercase();
    
    match (input_ext.as_str(), output_ext.as_str()) {
        // Image conversions
        ("jpg", "png") | ("jpeg", "png") | ("bmp", "png") | ("gif", "png") => {
            convert_image(&args.input, &args.output, "png")
                .context("Failed to convert image to PNG")?;
        }
        ("png", "jpg") | ("png", "jpeg") | ("bmp", "jpg") | ("gif", "jpg") => {
            convert_image(&args.input, &args.output, "jpg")
                .context("Failed to convert image to JPG")?;
        }
        ("png", "bmp") | ("jpg", "bmp") | ("jpeg", "bmp") | ("gif", "bmp") => {
            convert_image(&args.input, &args.output, "bmp")
                .context("Failed to convert image to BMP")?;
        }
        ("png", "gif") | ("jpg", "gif") | ("jpeg", "gif") | ("bmp", "gif") => {
            convert_image(&args.input, &args.output, "gif")
                .context("Failed to convert image to GIF")?;
        }
        
        // Same format conversions (copy with different extension)
        (input_ext, output_ext) if input_ext == output_ext => {
            copy_file(&args.input, &args.output)
                .context("Failed to copy file")?;
        }
        
        // Unsupported conversions
        _ => {
            anyhow::bail!("Unsupported conversion from {} to {}", input_ext, output_ext);
        }
    }
    
    println!("Successfully converted {:?} to {:?}", args.input, args.output);
    Ok(())
}

fn convert_image(input: &Path, output: &Path, format: &str) -> Result<()> {
    use image::ImageFormat;
    
    let img = image::open(input)?;
    let mut buf = Vec::new();
    
    match format {
        "png" => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)?;
        }
        "jpg" | "jpeg" => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Jpeg)?;
        }
        "bmp" => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Bmp)?;
        }
        "gif" => {
            img.write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Gif)?;
        }
        _ => {
            anyhow::bail!("Unsupported image format: {}", format);
        }
    }
    
    // Write to output file
    std::fs::write(output, buf)?;
    
    Ok(())
}

fn copy_file(input: &Path, output: &Path) -> Result<()> {
    std::fs::copy(input, output)?;
    Ok(())
}

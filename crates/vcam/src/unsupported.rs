use crate::{Device, Error, Format, Result, VirtualCamera};

pub fn devices() -> Result<Vec<Device>> {
    Ok(Vec::new())
}

pub fn open(_id: &str, _format: Format) -> Result<Box<dyn VirtualCamera>> {
    Err(Error::Unsupported(std::env::consts::OS.to_string()))
}

pub fn hint() -> Option<String> {
    Some(format!(
        "virtual cameras are not supported on {} yet",
        std::env::consts::OS
    ))
}

//! The DVD drives of a running VM, as its runner reports them in
//! `<vm>/media.state` (one line per drive: port, role, disc image).

use std::path::{Path, PathBuf};

pub struct DvdDrive {
    pub port: u8,
    /// "dvd" for the VM's own drive, "tools" for the Guest Tools disc.
    pub role: String,
    pub disc: Option<PathBuf>,
}

pub fn read(dir: &Path) -> Vec<DvdDrive> {
    let Ok(text) = std::fs::read_to_string(dir.join("media.state")) else { return vec![] };
    parse(&text)
}

fn parse(text: &str) -> Vec<DvdDrive> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(3, '\t');
            let port = f.next()?.parse().ok()?;
            let role = f.next()?.to_string();
            let disc = f.next().filter(|p| !p.is_empty()).map(PathBuf::from);
            Some(DvdDrive { port, role, disc })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn parses_drives() {
        let d = super::parse("0\tdvd\t/isos/Win 11.iso\n3\ttools\t\n");
        assert_eq!(d.len(), 2);
        assert_eq!(d[0].disc.as_deref(), Some(std::path::Path::new("/isos/Win 11.iso")));
        assert_eq!(d[1].role, "tools");
        assert!(d[1].disc.is_none());
    }
}

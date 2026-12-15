//! Places from locators: distances between stations and where the dish has to point.

use std::f64::consts::PI;

/// QO-100 (Es'hail-2) over the equator, degrees east.
pub const SATELLITE_LON: f64 = 25.9;
const EARTH_KM: f64 = 6_371.0;
/// Radius of the geostationary orbit in (equatorial) earth radii.
const ORBIT: f64 = 42_164.0 / 6_378.1;

/// Middle of a locator square (4 or 6 characters): latitude and longitude in degrees.
pub fn position(locator: &str) -> Option<(f64, f64)> {
    let b: Vec<u8> = locator.trim().bytes().map(|c| c.to_ascii_uppercase()).collect();
    if !matches!(b.len(), 4 | 6) {
        return None;
    }
    let at = |i: usize, first: u8, count: u8| b[i].checked_sub(first).filter(|v| *v < count).map(f64::from);
    let mut lon = at(0, b'A', 18)? * 20.0 + at(2, b'0', 10)? * 2.0 - 180.0;
    let mut lat = at(1, b'A', 18)? * 10.0 + at(3, b'0', 10)? - 90.0;
    if b.len() == 6 {
        lon += (at(4, b'A', 24)? + 0.5) / 12.0;
        lat += (at(5, b'A', 24)? + 0.5) / 24.0;
    } else {
        lon += 1.0;
        lat += 0.5;
    }
    Some((lat, lon))
}

/// Great-circle distance between two locators (km).
pub fn distance_km(from: &str, to: &str) -> Option<f64> {
    let ((lat1, lon1), (lat2, lon2)) = (position(from)?, position(to)?);
    let (p1, p2) = (lat1.to_radians(), lat2.to_radians());
    let (dp, dl) = (p2 - p1, (lon2 - lon1).to_radians());
    let a = (dp / 2.0).sin().powi(2) + p1.cos() * p2.cos() * (dl / 2.0).sin().powi(2);
    Some(2.0 * EARTH_KM * a.sqrt().min(1.0).asin())
}

/// Where a dish at a locator points to see the satellite.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pointing {
    /// Clockwise from true north, and above the horizon (degrees).
    pub azimuth: f64,
    pub elevation: f64,
    /// Turn of the feed from vertical, clockwise when looking at the satellite (degrees).
    pub skew: f64,
}

/// None when the locator is not one, or the satellite is below its horizon.
pub fn pointing(locator: &str) -> Option<Pointing> {
    let (lat, lon) = position(locator)?;
    let (phi, dl) = (lat.to_radians(), (SATELLITE_LON - lon).to_radians());
    // The satellite seen from the place: east, north and up (earth radii).
    let (east, north, up) = (ORBIT * dl.sin(), -ORBIT * dl.cos() * phi.sin(), ORBIT * dl.cos() * phi.cos() - 1.0);
    let elevation = up.atan2(east.hypot(north));
    if elevation <= 0.0 {
        return None;
    }
    let skew = if phi.abs() < 1e-6 { -(PI / 2.0).copysign(dl) } else { ((-dl).sin() / phi.tan()).atan() };
    Some(Pointing { azimuth: east.atan2(north).to_degrees().rem_euclid(360.0), elevation: elevation.to_degrees(), skew: skew.to_degrees() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locators() {
        assert_eq!(position("KM47"), Some((37.5, 29.0)));
        let (lat, lon) = position("jo62qm").unwrap();
        assert!((lat - 52.52).abs() < 0.03 && (lon - 13.375).abs() < 0.05, "{lat} {lon}");
        for bad in ["", "KM4", "ZZ00", "KMAB", "KM47zz", "ĞÜ47"] {
            assert_eq!(position(bad), None, "{bad}");
        }
    }

    #[test]
    fn distances() {
        assert!(distance_km("KM47", "KM47").unwrap() < 1e-6);
        // Berlin to Munich: about 500 km.
        let d = distance_km("JO62qm", "JN58sd").unwrap();
        assert!((d - 504.0).abs() < 12.0, "{d}");
        // Half round the world stays a number.
        assert!((distance_km("JJ00", "AJ00").unwrap() - EARTH_KM * PI).abs() < 250.0);
    }

    #[test]
    fn the_dish() {
        // Frankfurt: azimuth 158.6, elevation 31, the satellite to the east of south.
        let p = pointing("JO40ic").unwrap();
        assert!((p.azimuth - 158.0).abs() < 1.5 && (p.elevation - 31.0).abs() < 1.0, "{p:?}");
        assert!(p.skew < -10.0 && p.skew > -18.0, "counter-clockwise with the satellite to the east: {p:?}");
        // Denizli: nearly south, a little to the west.
        let p = pointing("KM47").unwrap();
        assert!((p.azimuth - 185.0).abs() < 1.0 && (p.elevation - 46.4).abs() < 1.0 && p.skew > 3.0 && p.skew < 5.0, "{p:?}");
        // South of the equator the dish looks north.
        let p = pointing("KG33").unwrap();
        assert!(p.azimuth < 10.0 || p.azimuth > 350.0, "{p:?}");
        // Not visible from New York.
        assert_eq!(pointing("FN30"), None);
    }
}

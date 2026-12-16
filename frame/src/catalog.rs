//! Full immersion's downloadable photo looks: 360° photos from Poly Haven (polyhaven.com, CC0),
//! their "Tonemapped JPG", 8192×4096. Each downloads the first time it's picked and is kept in
//! `~/.local/share/frame-mac-display/panoramas/`.
//!
//! **Append only**: a look's number is its place after the built-in looks, and sessions save
//! that number. New photos go at the end (any tab); never reorder or remove one.

/// The menu's tabs for these photos, in order.
pub const TABS: [&str; 9] = ["Sunsets", "Mountains", "Forest", "Coast & lakes", "Snow", "Desert", "Night", "City", "Indoors"];

/// A downloadable photo: its tab (index into `TABS`), Poly Haven's id, its name, and the
/// download's size in bytes (for the progress shown while it downloads).
pub struct Entry {
    pub tab: usize,
    pub id: &'static str,
    pub name: &'static str,
    pub bytes: u64,
}

pub const ENTRIES: [Entry; 90] = [
    Entry { tab: 0, id: "lilienstein", name: "Lilienstein", bytes: 9820679 },
    Entry { tab: 0, id: "the_sky_is_on_fire", name: "The Sky Is On Fire", bytes: 3467321 },
    Entry { tab: 0, id: "spruit_sunrise", name: "Spruit Sunrise", bytes: 6970982 },
    Entry { tab: 0, id: "kiara_1_dawn", name: "Kiara 1 Dawn", bytes: 5694761 },
    Entry { tab: 0, id: "aarfontein_dawn", name: "Aarfontein Dawn", bytes: 21171164 },
    Entry { tab: 0, id: "umhlanga_sunrise", name: "Umhlanga Sunrise", bytes: 5519579 },
    Entry { tab: 0, id: "pink_sunrise", name: "Pink Sunrise", bytes: 5036349 },
    Entry { tab: 0, id: "belfast_sunset", name: "Belfast Sunset", bytes: 25774689 },
    Entry { tab: 0, id: "grasslands_sunset", name: "Grasslands Sunset", bytes: 39412180 },
    Entry { tab: 0, id: "sunset_fairway", name: "Sunset Fairway", bytes: 5019201 },
    Entry { tab: 0, id: "lakeside_sunrise", name: "Lakeside Sunrise", bytes: 42220348 },
    Entry { tab: 0, id: "qwantani_dusk_2", name: "Qwantani Dusk 2", bytes: 42529987 },
    Entry { tab: 0, id: "rogland_sunset", name: "Rogland Sunset", bytes: 51788112 },
    Entry { tab: 1, id: "kloppenheim_06", name: "Kloppenheim 06", bytes: 4142445 },
    Entry { tab: 1, id: "golden_gate_hills", name: "Golden Gate Hills", bytes: 42427096 },
    Entry { tab: 1, id: "immenstadter_horn", name: "Immenstädter Horn", bytes: 9632498 },
    Entry { tab: 1, id: "clarens_midday", name: "Clarens Midday", bytes: 40962566 },
    Entry { tab: 1, id: "table_mountain_1", name: "Table Mountain 1", bytes: 4969194 },
    Entry { tab: 1, id: "gamrig", name: "Gamrig", bytes: 7703514 },
    Entry { tab: 1, id: "kloofendal_48d_partly_cloudy", name: "Kloofendal 48d Partly Cloudy", bytes: 5275330 },
    Entry { tab: 1, id: "syferfontein_1d_clear", name: "Syferfontein 1d Clear", bytes: 4536247 },
    Entry { tab: 1, id: "qwantani", name: "Qwantani", bytes: 5226706 },
    Entry { tab: 1, id: "spaichingen_hill", name: "Spaichingen Hill", bytes: 52790943 },
    Entry { tab: 2, id: "meadow_2", name: "Meadow 2", bytes: 51148187 },
    Entry { tab: 2, id: "je_gray_02", name: "J&E Gray 02", bytes: 63557696 },
    Entry { tab: 2, id: "rainforest_trail", name: "Rainforest Trail", bytes: 76530078 },
    Entry { tab: 2, id: "misty_pines", name: "Misty Pines", bytes: 8695696 },
    Entry { tab: 2, id: "lauter_waterfall", name: "Lauter Waterfall", bytes: 14305348 },
    Entry { tab: 2, id: "autumn_forest_04", name: "Autumn Forest 04", bytes: 68042223 },
    Entry { tab: 2, id: "mossy_forest", name: "Mossy Forest", bytes: 11070548 },
    Entry { tab: 2, id: "blue_grotto", name: "Blue Grotto", bytes: 9114059 },
    Entry { tab: 2, id: "river_walk_1", name: "River Walk 1", bytes: 12468624 },
    Entry { tab: 2, id: "autumn_park", name: "Autumn Park", bytes: 8285763 },
    Entry { tab: 2, id: "sunflowers", name: "Sunflowers", bytes: 7095284 },
    Entry { tab: 2, id: "chinese_garden", name: "Chinese Garden", bytes: 8195195 },
    Entry { tab: 2, id: "symmetrical_garden_02", name: "Symmetrical Garden 02", bytes: 51394720 },
    Entry { tab: 3, id: "cannon", name: "Cannon", bytes: 5104291 },
    Entry { tab: 3, id: "resting_place", name: "Resting Place", bytes: 41480743 },
    Entry { tab: 3, id: "cape_hill", name: "Cape Hill", bytes: 5003452 },
    Entry { tab: 3, id: "lakeside", name: "Lakeside", bytes: 4538493 },
    Entry { tab: 3, id: "simons_town_rocks", name: "Simon's Town Rocks", bytes: 6454080 },
    Entry { tab: 3, id: "lake_pier", name: "Lake Pier", bytes: 38261856 },
    Entry { tab: 3, id: "rural_landscape", name: "Rural Landscape", bytes: 4722775 },
    Entry { tab: 3, id: "quattro_canti", name: "Quattro Canti", bytes: 5975266 },
    Entry { tab: 4, id: "snowy_park_01", name: "Snowy Park 01", bytes: 5124952 },
    Entry { tab: 4, id: "snowy_field", name: "Snowy Field", bytes: 4465689 },
    Entry { tab: 4, id: "winter_lake_01", name: "Winter Lake 01", bytes: 2049120 },
    Entry { tab: 4, id: "winter_evening", name: "Winter Evening", bytes: 2760539 },
    Entry { tab: 4, id: "snowy_forest_path_01", name: "Snowy Forest Path 01", bytes: 6313595 },
    Entry { tab: 4, id: "snowy_hillside", name: "Snowy Hillside", bytes: 4204035 },
    Entry { tab: 4, id: "birchwood", name: "Birchwood", bytes: 3678368 },
    Entry { tab: 5, id: "goegap", name: "Goegap", bytes: 6050862 },
    Entry { tab: 5, id: "goegap_road", name: "Goegap Road", bytes: 54944945 },
    Entry { tab: 5, id: "the_lost_city", name: "The Lost City", bytes: 4563766 },
    Entry { tab: 5, id: "valley_of_desolation", name: "Valley Of Desolation", bytes: 20280496 },
    Entry { tab: 5, id: "dry_cracked_lake", name: "Dry Cracked Lake", bytes: 45135528 },
    Entry { tab: 5, id: "noga", name: "Noga", bytes: 7544072 },
    Entry { tab: 6, id: "moonless_golf", name: "Moonless Golf", bytes: 3880095 },
    Entry { tab: 6, id: "dikhololo_night", name: "Dikhololo Night", bytes: 9443888 },
    Entry { tab: 6, id: "satara_night_no_lamps", name: "Satara Night (No Lamps)", bytes: 7975332 },
    Entry { tab: 6, id: "kloppenheim_02", name: "Kloppenheim 02", bytes: 7035933 },
    Entry { tab: 6, id: "rogland_clear_night", name: "Rogland Clear Night", bytes: 53693389 },
    Entry { tab: 6, id: "moonlit_golf", name: "Moonlit Golf", bytes: 7127492 },
    Entry { tab: 6, id: "solitude_night", name: "Solitude Night", bytes: 11722717 },
    Entry { tab: 6, id: "clarens_night_02", name: "Clarens Night 02", bytes: 51528821 },
    Entry { tab: 6, id: "pond_bridge_night", name: "Pond Bridge Night", bytes: 6854793 },
    Entry { tab: 6, id: "cobblestone_street_night", name: "Cobblestone Street Night", bytes: 51322376 },
    Entry { tab: 6, id: "blue_lagoon_night", name: "Blue Lagoon Night", bytes: 3792719 },
    Entry { tab: 6, id: "st_peters_square_night", name: "St. Peters Square Night", bytes: 57986448 },
    Entry { tab: 7, id: "canary_wharf", name: "Canary Wharf", bytes: 6175039 },
    Entry { tab: 7, id: "potsdamer_platz", name: "Potsdamer Platz", bytes: 4207224 },
    Entry { tab: 7, id: "ulmer_muenster", name: "Ulmer Muenster", bytes: 6428304 },
    Entry { tab: 7, id: "docklands_02", name: "Docklands 02", bytes: 42038283 },
    Entry { tab: 7, id: "san_giuseppe_bridge", name: "San Giuseppe Bridge", bytes: 4532714 },
    Entry { tab: 7, id: "museumplein", name: "Museumplein", bytes: 5787841 },
    Entry { tab: 7, id: "modern_evening_street", name: "Modern Evening Street", bytes: 42225088 },
    Entry { tab: 7, id: "german_town_street", name: "German Town Street", bytes: 36966992 },
    Entry { tab: 7, id: "sunset_jhbcentral", name: "Joburg Central Sunset", bytes: 31418988 },
    Entry { tab: 8, id: "fireplace", name: "Fireplace", bytes: 4528196 },
    Entry { tab: 8, id: "cayley_interior", name: "Cayley Interior", bytes: 4583075 },
    Entry { tab: 8, id: "lebombo", name: "Lebombo", bytes: 1873244 },
    Entry { tab: 8, id: "artist_workshop", name: "Artist Workshop", bytes: 5156645 },
    Entry { tab: 8, id: "paul_lobe_haus", name: "Paul Lobe Haus", bytes: 4855208 },
    Entry { tab: 8, id: "ballroom", name: "Ballroom", bytes: 5086299 },
    Entry { tab: 8, id: "royal_esplanade", name: "Royal Esplanade", bytes: 4956102 },
    Entry { tab: 8, id: "leadenhall_market", name: "Leadenhall Market", bytes: 7380874 },
    Entry { tab: 8, id: "thatch_chapel", name: "Thatch Chapel", bytes: 54674725 },
    Entry { tab: 8, id: "wooden_lounge", name: "Wooden Lounge", bytes: 4557177 },
    Entry { tab: 8, id: "comfy_cafe", name: "Comfy Café", bytes: 3407886 },
    Entry { tab: 8, id: "dancing_hall", name: "Dancing Hall", bytes: 41980471 },
];

/// Where Poly Haven serves a photo's tonemapped JPG.
pub fn url(id: &str) -> String {
    format!("https://dl.polyhaven.org/file/ph-assets/HDRIs/extra/Tonemapped%20JPG/{id}.jpg")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_poly_havens() {
        // (as checked by hand: a literal "%%20" here once made every download fail with 400)
        assert_eq!(
            url("lilienstein"),
            "https://dl.polyhaven.org/file/ph-assets/HDRIs/extra/Tonemapped%20JPG/lilienstein.jpg"
        );
        for e in &ENTRIES {
            assert!(e.tab < TABS.len(), "{}", e.id);
            assert!(e.id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'), "{}", e.id);
        }
    }
}

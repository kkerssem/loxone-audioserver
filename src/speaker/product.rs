//! A speaker's product type and brand as shown to people ("Mu-so Qb 2nd Generation", "Naim"),
//! from the short model names speakers announce ("Mu-so Qb", "LS60W").

use super::{DiscoveredSpeaker, SpeakerKind};

/// Announced model (lowercase, letters and digits only) → product type. The StreamUnlimited
/// platform of [`SpeakerKind::NaimStream800`] is the Mu-so's second generation.
const MODELS: &[(SpeakerKind, &str, &str)] = &[
    (
        SpeakerKind::NaimStream800,
        "musoqb",
        "Mu-so Qb 2nd Generation",
    ),
    (SpeakerKind::NaimStream800, "muso", "Mu-so 2nd Generation"),
    (SpeakerKind::KefStream800, "ls60w", "LS60 Wireless"),
    (SpeakerKind::KefStream800, "ls60wireless", "LS60 Wireless"),
    (SpeakerKind::KefStream800, "lsxii", "LSX II"),
    (SpeakerKind::KefStream800, "lsxiilt", "LSX II LT"),
    (SpeakerKind::KefStream800, "ls50wii", "LS50 Wireless II"),
    (
        SpeakerKind::KefStream800,
        "ls50wirelessii",
        "LS50 Wireless II",
    ),
    (SpeakerKind::KefLegacy, "lsx", "LSX"),
    (SpeakerKind::KefLegacy, "ls50w", "LS50 Wireless"),
    // B&O announces no model: the type number its id starts with.
    (SpeakerKind::Beo, "2730", "Beoplay M3"),
];

fn lookup(kind: SpeakerKind, model: &str) -> Option<&'static str> {
    let key: String = model
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .collect::<String>()
        .to_ascii_lowercase();
    MODELS
        .iter()
        .find(|(k, m, _)| *k == kind && *m == key)
        .map(|&(_, _, product)| product)
}

pub fn brand(kind: SpeakerKind) -> &'static str {
    match kind {
        SpeakerKind::KefStream800 | SpeakerKind::KefLegacy => "KEF",
        SpeakerKind::NaimStream800 => "Naim",
        SpeakerKind::Beo => "Bang & Olufsen",
    }
}

/// The product type of a discovered speaker: from its announced model, else the start of its
/// id (`ls60w-<uuid>`, `2730.…`). An unknown model is shown as announced, without the brand.
pub fn product_type(speaker: &DiscoveredSpeaker) -> String {
    let id_start = speaker.id.split(['-', '.']).next().unwrap_or_default();
    if let Some(product) =
        lookup(speaker.kind, &speaker.model).or_else(|| lookup(speaker.kind, id_start))
    {
        return product.to_string();
    }
    let announced = if speaker.model.is_empty() {
        &speaker.name
    } else {
        &speaker.model
    };
    announced
        .strip_prefix(brand(speaker.kind))
        .map(str::trim)
        .filter(|rest| !rest.is_empty())
        .unwrap_or(announced)
        .to_string()
}

/// The type shown for a speaker known only by its address and kind.
pub fn generic_type(kind: SpeakerKind) -> &'static str {
    match kind {
        SpeakerKind::KefStream800 => "Wireless speaker (W2)",
        SpeakerKind::NaimStream800 => "Mu-so 2nd Generation",
        SpeakerKind::KefLegacy => "Wireless speaker (first generation)",
        SpeakerKind::Beo => "BeoLink speaker",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn product(kind: SpeakerKind, id: &str, model: &str, name: &str) -> String {
        product_type(&DiscoveredSpeaker {
            id: id.into(),
            kind,
            name: name.into(),
            model: model.into(),
            host: "h".into(),
        })
    }

    #[test]
    fn announced_models_become_product_types() {
        use SpeakerKind::*;
        let qb = product(NaimStream800, "naims810x-1", "Mu-so Qb", "Living room");
        assert_eq!(qb, "Mu-so Qb 2nd Generation");
        // No model announced: the id tells.
        assert_eq!(
            product(KefStream800, "ls60w-444c", "", "Study"),
            "LS60 Wireless"
        );
        assert_eq!(
            product(KefLegacy, "02:00:5e:00:00:01", "LSX", "KEF LSX"),
            "LSX"
        );
        let jid = "2730.1200316.0@products.bang-olufsen.com";
        assert_eq!(product(Beo, jid, "", "Kitchen"), "Beoplay M3");
    }

    #[test]
    fn unknown_models_keep_their_own_name() {
        use SpeakerKind::*;
        assert_eq!(product(KefStream800, "x-1", "KEF XIO", "Den"), "XIO");
        assert_eq!(product(Beo, "9.9", "", "Beosound 2"), "Beosound 2");
        assert_eq!(product(KefStream800, "x-1", "", "KEF"), "KEF");
    }
}

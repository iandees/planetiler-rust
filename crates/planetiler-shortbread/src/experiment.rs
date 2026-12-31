//! Port of `Experiment.java`: the optional, *beyond-spec* features the [`Shortbread`](crate::Shortbread) profile can
//! emit. Each value is one deviation from Shortbread 1.0/1.1, and none is produced unless enabled with the
//! `--shortbread_experiments` argument. `docs/extensions.md` in this crate documents every one of them.

use std::collections::BTreeSet;

/// A beyond-spec feature.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Experiment {
    Buildings3d,
    LocaleNames,
    IslandLabels,
    AddressDetails,
    BridgeNames,
    EarlyAttributes,
    MountainPeaks,
}

impl Experiment {
    pub const ALL: [Experiment; 7] = [
        Experiment::Buildings3d,
        Experiment::LocaleNames,
        Experiment::IslandLabels,
        Experiment::AddressDetails,
        Experiment::BridgeNames,
        Experiment::EarlyAttributes,
        Experiment::MountainPeaks,
    ];

    /// The name used on the command line.
    pub fn token(self) -> &'static str {
        match self {
            Experiment::Buildings3d => "3d_buildings",
            Experiment::LocaleNames => "locale_names",
            Experiment::IslandLabels => "island_labels",
            Experiment::AddressDetails => "address_details",
            Experiment::BridgeNames => "bridge_names",
            Experiment::EarlyAttributes => "early_attributes",
            Experiment::MountainPeaks => "mountain_peaks",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Experiment::Buildings3d => {
                "3D buildings: height/min_height on buildings, building:part polygons marked part=true, hide_3d on \
                 outlines"
            }
            Experiment::LocaleNames => {
                "geofenced name_<lang> fallback inside matching countries (adds the Natural Earth admin_0 source)"
            }
            Experiment::IslandLabels => "place_labels for islands mapped as polygons (not just nodes)",
            Experiment::AddressDetails => "addr:unit and addr:block attributes on the addresses layer",
            Experiment::BridgeNames => "name attribute on bridge polygons",
            Experiment::EarlyAttributes => {
                "link from z5 and service from z10 on streets, 1.0 bicycle/horse from z13 (shortbread-docs #184)"
            }
            Experiment::MountainPeaks => {
                "mountain_peaks layer: peak, volcano, saddle and mountain pass nodes with kind, name, ele \
                 (shortbread-docs #137)"
            }
        }
    }

    fn by_token(token: &str) -> Option<Experiment> {
        Experiment::ALL.into_iter().find(|e| e.token() == token)
    }

    fn token_list() -> String {
        let mut tokens = Experiment::ALL.map(Experiment::token);
        tokens.sort_unstable();
        tokens.join(", ")
    }

    /// Help text for the `--shortbread_experiments` argument.
    pub fn help() -> String {
        format!(
            "comma-separated beyond-spec experiments to enable: 'all', 'none' (default = strict spec), or any of: {}",
            Experiment::token_list()
        )
    }

    /// Parses tokens (each `all`, `none`, or an experiment [`Experiment::token`]) into a set. Blanks and `none` are
    /// ignored, `all` expands to every experiment, and the deprecated `building_heights` / `building_parts` tokens
    /// enable [`Experiment::Buildings3d`] with a warning. Fails on an unknown token.
    pub fn parse<S: AsRef<str>>(tokens: &[S]) -> anyhow::Result<BTreeSet<Experiment>> {
        let mut result = BTreeSet::new();
        for raw in tokens {
            let raw = raw.as_ref();
            let token = raw.trim().to_lowercase();
            match token.as_str() {
                "" | "none" => {}
                "all" => result.extend(Experiment::ALL),
                // tokens of experiments that were merged into another one
                "building_heights" | "building_parts" => {
                    tracing::warn!(
                        "Shortbread experiment '{token}' is deprecated, use '{}' instead; it enables heights, building \
                         parts and hide_3d together",
                        Experiment::Buildings3d.token()
                    );
                    result.insert(Experiment::Buildings3d);
                }
                _ => match Experiment::by_token(&token) {
                    Some(experiment) => {
                        result.insert(experiment);
                    }
                    None => anyhow::bail!(
                        "Unknown shortbread experiment '{raw}'. Valid values: all, none, {}",
                        Experiment::token_list()
                    ),
                },
            }
        }
        Ok(result)
    }
}

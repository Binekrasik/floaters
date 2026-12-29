//! Packs cards of one size into a circle, outwards from the middle, with slightly uneven
//! space between them.
//!
//! Every card takes the free place nearest to the middle and keeps others away by its own margin.
//! A place only depends on the cards before it, so another card joins at the rim and moves none.
use std::{
    collections::HashMap,
    f64::consts::{GOLDEN_RATIO, TAU},
};

/// Directions from the middle in which places are looked for.
const DIRECTIONS: u32 = 360;
/// The smallest and largest margin of a card, as shares of its width.
const MARGINS: (f64, f64) = (0.07, 0.12);
/// How much farther out than others a direction may be filled, which roughens the rim.
const ROUGHNESS: f64 = 0.05;
/// Overlaps that are only rounding, in logical pixels.
const ROUNDING: f64 = 1e-6;

/// A number from 0 to 1 that looks random and is always the same for `index`.
fn uneven(index: u32) -> f64 {
    // Multiples of the golden ratio never repeat, and squaring them hides their regular steps.
    let step = f64::from(index % 4096) + 1.0;
    (step * step * GOLDEN_RATIO).fract()
}

/// The middle of a card that was placed, and the space around it that is taken.
#[derive(Clone, Copy)]
struct Placed {
    x: f64,
    y: f64,
    /// Another card's middle has to be this far away in one of the two directions.
    reach: (f64, f64),
}
impl Placed {
    fn blocks(&self, x: f64, y: f64) -> bool {
        (x - self.x).abs() < self.reach.0 - ROUNDING && (y - self.y).abs() < self.reach.1 - ROUNDING
    }
    /// Where a ray from the middle that is in its space leaves that.
    fn end_along(&self, (dx, dy): (f64, f64)) -> f64 {
        let end = |middle: f64, reach: f64, step: f64| {
            if step.abs() < 1e-9 {
                f64::INFINITY
            } else {
                (middle + reach * step.signum()) / step
            }
        };
        end(self.x, self.reach.0, dx).min(end(self.y, self.reach.1, dy))
    }
}

/// Cards by where they are, to find the ones around a point.
struct Neighbourhood {
    cell: (f64, f64),
    cards: HashMap<(i64, i64), Vec<Placed>>,
}
impl Neighbourhood {
    #[expect(
        clippy::cast_possible_truncation,
        reason = "a float outside the range becomes the nearest number in it"
    )]
    fn cell(&self, x: f64, y: f64) -> (i64, i64) {
        (
            (x / self.cell.0).floor() as i64,
            (y / self.cell.1).floor() as i64,
        )
    }
    fn add(&mut self, card: Placed) {
        let cell = self.cell(card.x, card.y);
        self.cards.entry(cell).or_default().push(card);
    }
    /// A card whose space the point is in. No space reaches farther than one cell.
    fn blocking(&self, x: f64, y: f64) -> Option<&Placed> {
        let (column, row) = self.cell(x, y);
        (column - 1..=column + 1)
            .flat_map(|column| (row - 1..=row + 1).map(move |row| (column, row)))
            .filter_map(|cell| self.cards.get(&cell))
            .flatten()
            .find(|card| card.blocks(x, y))
    }
}

/// A direction from the middle and where its first free place is.
struct Ray {
    towards: (f64, f64),
    free: f64,
    /// How far away a place on it counts as, for each pixel.
    weight: f64,
}

/// The middles of `count` cards of the size `card`, relative to the first one. `stretch` is how
/// much wider than tall the shape is: 1 for a circle.
pub(super) fn places(count: u32, card: (f64, f64), stretch: f64) -> Vec<(f64, f64)> {
    let widest = card.0 * MARGINS.1;
    let mut neighbours = Neighbourhood {
        cell: (card.0 + widest, card.1 + widest),
        cards: HashMap::new(),
    };
    let mut rays: Vec<_> = (0..DIRECTIONS)
        .map(|index| {
            // Off the axes, so that no two directions are exactly as good.
            let (dy, dx) = ((f64::from(index) + 0.37) * TAU / f64::from(DIRECTIONS)).sin_cos();
            Ray {
                towards: (dx, dy),
                free: 0.0,
                weight: (dx / stretch).hypot(dy) * (1.0 + ROUGHNESS * uneven(index)),
            }
        })
        .collect();
    (0..count)
        .map(|index| {
            let (x, y) = rays
                .iter()
                .min_by(|a, b| (a.free * a.weight).total_cmp(&(b.free * b.weight)))
                .map_or((0.0, 0.0), |ray| {
                    (ray.towards.0 * ray.free, ray.towards.1 * ray.free)
                });
            let margin = card.0 * (MARGINS.0 + (MARGINS.1 - MARGINS.0) * uneven(index));
            let placed = Placed {
                x,
                y,
                reach: (card.0 + margin, card.1 + margin),
            };
            neighbours.add(placed);
            for ray in &mut rays {
                let (dx, dy) = ray.towards;
                if placed.blocks(dx * ray.free, dy * ray.free) {
                    // Every step leaves a card for good, as the ray only goes outwards.
                    while let Some(card) = neighbours.blocking(dx * ray.free, dy * ray.free) {
                        ray.free = card.end_along(ray.towards).max(ray.free + ROUNDING);
                    }
                }
            }
            (x, y)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CARD: (f64, f64) = (280.0, 190.0);

    #[test]
    fn cards_keep_slightly_uneven_distances_and_never_touch() {
        let places = places(1024, CARD, 1.0);
        let mut gaps = Vec::new();
        for (index, a) in places.iter().enumerate() {
            let gap = |b: &(f64, f64)| ((a.0 - b.0).abs() - CARD.0).max((a.1 - b.1).abs() - CARD.1);
            let nearest = places
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .map(|(_, b)| gap(b))
                .fold(f64::INFINITY, f64::min);
            assert!(nearest >= CARD.0 * MARGINS.0 - 0.01, "{index}: {nearest}");
            gaps.push(nearest);
        }
        gaps.sort_by(f64::total_cmp);
        assert!(gaps[900] > gaps[100] * 1.1, "the gaps differ");
        assert!(gaps[900] <= CARD.0 * MARGINS.1 + 0.01, "but not by much");
    }

    #[test]
    fn many_cards_form_a_filled_circle() {
        let places = places(600, CARD, 1.0);
        let extent = |part: fn(&(f64, f64)) -> f64| {
            let values = || places.iter().map(part);
            values().fold(f64::MIN, f64::max) - values().fold(f64::MAX, f64::min)
        };
        let (width, height) = (extent(|place| place.0), extent(|place| place.1));
        assert!((0.9..1.1).contains(&(width / height)), "{width} x {height}");
        let radius = width.max(height) / 2.0;
        let taken = 600.0 * CARD.0 * CARD.1 / (TAU / 2.0 * radius * radius);
        assert!(taken > 0.6, "{taken} of the circle is cards");
        let mean = places.iter().map(|(x, y)| x.hypot(*y)).sum::<f64>() / 600.0;
        assert!(
            (mean / radius - 2.0 / 3.0).abs() < 0.08,
            "they are spread like in a disc"
        );
    }

    #[test]
    fn another_card_moves_none_of_the_others() {
        let more = places(300, CARD, 1.0);
        assert_eq!(places(299, CARD, 1.0), more[..299]);
        assert_eq!(more[0], (0.0, 0.0));
    }
}

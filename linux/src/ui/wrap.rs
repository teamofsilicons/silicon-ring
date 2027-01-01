//! The call's controls in one centred row, close together when there is little room, and in two
//! rows when that is not enough.

use adw::subclass::prelude::*;
use gtk::glib;

mod imp {
    use adw::prelude::*;
    use gtk::gdk;

    use super::*;

    /// Space between controls, and between them when they are close together.
    const WIDE: i32 = 28;
    const CLOSE: i32 = 10;
    /// Space between two rows.
    const ROWS: i32 = 12;

    #[derive(Default)]
    pub struct WrapLayout;

    #[glib::object_subclass]
    impl ObjectSubclass for WrapLayout {
        const NAME: &'static str = "RingWrapLayout";
        type Type = super::WrapLayout;
        type ParentType = gtk::LayoutManager;
    }

    impl ObjectImpl for WrapLayout {}

    impl LayoutManagerImpl for WrapLayout {
        fn request_mode(&self, _widget: &gtk::Widget) -> gtk::SizeRequestMode {
            gtk::SizeRequestMode::HeightForWidth
        }

        fn measure(
            &self,
            widget: &gtk::Widget,
            orientation: gtk::Orientation,
            for_size: i32,
        ) -> (i32, i32, i32, i32) {
            let children = children(widget);
            let widths: Vec<i32> = children.iter().map(width).collect();
            if orientation == gtk::Orientation::Horizontal {
                let half = widths.len().div_ceil(2).max(1);
                let least = widths.chunks(half).map(|row| along(row, CLOSE)).max();
                return (least.unwrap_or(0), along(&widths, WIDE), -1, -1);
            }
            let (per_row, _) = rows(&widths, for_size);
            let heights: Vec<i32> = children.chunks(per_row).map(row_height).collect();
            let total = along(&heights, ROWS);
            (total, total, -1, -1)
        }

        fn allocate(&self, widget: &gtk::Widget, whole: i32, _height: i32, _baseline: i32) {
            let children = children(widget);
            let widths: Vec<i32> = children.iter().map(width).collect();
            let (per_row, space) = rows(&widths, whole);
            let mut y = 0;
            for (row, widths) in children.chunks(per_row).zip(widths.chunks(per_row)) {
                let height = row_height(row);
                let mut x = (whole - along(widths, space)) / 2;
                for (child, width) in row.iter().zip(widths) {
                    child.size_allocate(&gdk::Rectangle::new(x, y, *width, height), -1);
                    x += width + space;
                }
                y += height + ROWS;
            }
        }
    }

    fn children(widget: &gtk::Widget) -> Vec<gtk::Widget> {
        std::iter::successors(widget.first_child(), |child| child.next_sibling())
            .filter(|child| child.should_layout())
            .collect()
    }

    fn width(child: &gtk::Widget) -> i32 {
        child.measure(gtk::Orientation::Horizontal, -1).1
    }

    fn row_height(row: &[gtk::Widget]) -> i32 {
        row.iter()
            .map(|child| child.measure(gtk::Orientation::Vertical, -1).1)
            .max()
            .unwrap_or(0)
    }

    /// The length of `sizes` in a line with `space` between them.
    pub(super) fn along(sizes: &[i32], space: i32) -> i32 {
        sizes.iter().sum::<i32>() + space * (sizes.len() as i32 - 1).max(0)
    }

    /// How many go in a row that is `whole` wide (-1 for as wide as they like), and the space
    /// between them.
    pub(super) fn rows(widths: &[i32], whole: i32) -> (usize, i32) {
        let all = widths.len().max(1);
        if whole < 0 || along(widths, WIDE) <= whole {
            (all, WIDE)
        } else if along(widths, CLOSE) <= whole {
            (all, CLOSE)
        } else {
            (all.div_ceil(2), CLOSE)
        }
    }
}

glib::wrapper! {
    pub struct WrapLayout(ObjectSubclass<imp::WrapLayout>) @extends gtk::LayoutManager;
}

impl WrapLayout {
    pub fn new() -> WrapLayout {
        glib::Object::new()
    }
}

#[cfg(test)]
mod tests {
    use super::imp::{along, rows};

    #[test]
    fn controls_move_together_before_they_take_a_second_row() {
        let six = [56, 56, 56, 56, 56, 64];
        assert_eq!(along(&six, 10), 394);
        assert_eq!(rows(&six, -1), (6, 28));
        assert_eq!(rows(&six, 600), (6, 28));
        assert_eq!(rows(&six, 420), (6, 10));
        assert_eq!(rows(&six, 328), (3, 10));
        // Five fitted a narrow window before there were six.
        assert_eq!(rows(&six[1..], 328), (5, 10));
        assert_eq!(rows(&[], 328), (1, 28));
    }
}

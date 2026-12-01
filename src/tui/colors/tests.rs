use super::*;

#[test]
fn each_quantity_has_its_own_colour() {
    let colours = [
        TokenQuantity::Input.color(),
        TokenQuantity::Output.color(),
        TokenQuantity::Reasoning.color(),
        TokenQuantity::Cache.color(),
    ];
    for (i, left) in colours.iter().enumerate() {
        for right in colours.iter().skip(i + 1) {
            assert_ne!(left, right, "two quantities share one colour");
        }
    }
}

#[test]
fn a_figure_of_a_quantity_is_drawn_in_that_quantities_colour() {
    for quantity in [
        TokenQuantity::Input,
        TokenQuantity::Output,
        TokenQuantity::Reasoning,
        TokenQuantity::Cache,
    ] {
        assert_eq!(quantity.style().fg, Some(quantity.color()));
    }
}

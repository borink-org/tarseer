// Parts are built and encoded on several threads, and leave in walk order.

use std::collections::VecDeque;

/// Values that are numbered from 0, arrive in any order, and leave in the
/// order of their numbers.
pub(crate) struct InOrder<T> {
    // The values that have not left, from the next one to leave on. `None`
    // keeps the place of a value that has not arrived.
    waiting: VecDeque<Option<T>>,
    // How many values have left, which is the number of the next to leave.
    left: usize,
}

impl<T> Default for InOrder<T> {
    fn default() -> Self {
        Self {
            waiting: VecDeque::new(),
            left: 0,
        }
    }
}

impl<T> InOrder<T> {
    /// Keeps the value with this number until its turn. Returns `true` if it
    /// is the next to leave.
    pub fn keep(&mut self, number: usize, value: T) -> bool {
        let place = number - self.left;
        if self.waiting.len() <= place {
            self.waiting.resize_with(place + 1, || None);
        }
        self.waiting[place] = Some(value);
        place == 0
    }

    /// Takes the next value to leave, if it has arrived.
    pub fn take_next(&mut self) -> Option<T> {
        let value = self.waiting.front_mut()?.take()?;
        self.waiting.pop_front();
        self.left += 1;
        Some(value)
    }

    /// The lowest number of a value that arrived and has not left, if there
    /// is one.
    pub fn first_kept(&self) -> Option<usize> {
        let place = self.waiting.iter().position(Option::is_some)?;
        Some(self.left + place)
    }
}

#[cfg(test)]
mod tests {
    use super::InOrder;

    #[test]
    fn values_leave_in_the_order_of_their_numbers() {
        let mut values = InOrder::default();
        assert!(!values.keep(2, 'c'));
        assert!(!values.keep(1, 'b'));
        assert_eq!(values.take_next(), None);
        assert!(values.keep(0, 'a'));
        assert_eq!(values.take_next(), Some('a'));
        assert_eq!(values.take_next(), Some('b'));
        assert_eq!(values.take_next(), Some('c'));
        assert_eq!(values.take_next(), None);
        assert!(values.keep(3, 'd'));
        assert_eq!(values.take_next(), Some('d'));
    }

    #[test]
    fn the_first_kept_value_is_the_one_that_waits_for_an_earlier_number() {
        let mut values = InOrder::default();
        assert_eq!(values.first_kept(), None);
        values.keep(0, 'a');
        values.take_next();
        values.keep(3, 'd');
        values.keep(2, 'c');
        assert_eq!(values.first_kept(), Some(2));
    }
}

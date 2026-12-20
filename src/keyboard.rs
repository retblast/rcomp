//! The seat exposes one es,us keymap. Each device selects its initial group.
#[derive(Default)]
pub struct Layouts {
	swapped: bool,
	consumed_k: bool,
}

pub fn starts_in_us(name: &str) -> bool {
	let name = name.trim();
	name.eq_ignore_ascii_case("dakai")
		|| name.eq_ignore_ascii_case("dakai keyboard")
		|| name.eq_ignore_ascii_case("dakai-keyboard")
}

impl Layouts {
	pub fn group(&self, us_first: bool) -> u32 {
		u32::from(self.swapped ^ us_first)
	}

	pub fn intercept(&mut self, code: u32, pressed: bool, shortcut: bool) -> bool {
		const KEY_K: u32 = 37;
		if code != KEY_K {
			return false;
		}
		if !pressed {
			return std::mem::take(&mut self.consumed_k);
		}
		if shortcut && !self.consumed_k {
			self.swapped = !self.swapped;
			self.consumed_k = true;
		}
		self.consumed_k
	}
}

#[test]
fn test_keyboard_opposite_layouts_and_shortcut_release() {
	let mut layouts = Layouts::default();
	let laptop = starts_in_us("keyd virtual keyboard");
	let external = starts_in_us("DaKai Keyboard");
	assert!(starts_in_us("DaKai"));
	assert!(!starts_in_us("DaKai mouse"));
	assert_eq!((layouts.group(laptop), layouts.group(external)), (0, 1));
	assert!(layouts.intercept(37, true, true));
	assert!(layouts.intercept(37, true, true));
	assert!(layouts.intercept(37, false, false));
	assert_eq!((layouts.group(laptop), layouts.group(external)), (1, 0));
	assert!(!layouts.intercept(37, true, false));
	assert!(!layouts.intercept(37, false, true));
}

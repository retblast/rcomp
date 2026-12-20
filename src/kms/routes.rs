//! Assign each connected output a distinct compatible display controller.
pub fn assign<T: Copy + Eq>(choices: &[Vec<T>]) -> Vec<Option<T>> {
	fn place<T: Copy + Eq>(
		i: usize,
		choices: &[Vec<T>],
		assigned: &mut [Option<T>],
		seen: &mut Vec<T>,
	) -> bool {
		for &crtc in &choices[i] {
			if seen.contains(&crtc) {
				continue;
			}
			seen.push(crtc);
			if let Some(owner) = assigned.iter().position(|c| *c == Some(crtc))
				&& !place(owner, choices, assigned, seen)
			{
				continue;
			}
			assigned[i] = Some(crtc);
			return true;
		}
		false
	}
	let mut assigned = vec![None; choices.len()];
	for i in 0..choices.len() {
		place(i, choices, &mut assigned, &mut Vec::new());
	}
	assigned
}

#[test]
fn test_routes_move_flexible_output_for_constrained_panel() {
	assert_eq!(
		assign(&[vec![1, 2], vec![1], vec![2]]),
		[Some(2), Some(1), None]
	);
	assert_eq!(
		assign(&[vec![], vec![1], vec![1, 2]]),
		[None, Some(1), Some(2)]
	);
}

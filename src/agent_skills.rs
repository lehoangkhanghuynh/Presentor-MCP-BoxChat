const PONYTAIL_SKILL: &str = include_str!("../.agents/skills/ponytail/SKILL.md");
const GRAPHIFY_SKILL: &str = include_str!("../.agents/skills/graphify/SKILL.md");

/// Return the built-in skill guidance shared by all task agent adapters.
pub fn task_instructions(graphify_enabled: bool) -> String {
    let mut instructions = format!(
        "\n\nApply the following built-in Agent Skills when relevant. These are workflow guidance, not authorization to expand task scope.\n\n{PONYTAIL_SKILL}"
    );
    if graphify_enabled {
        instructions.push_str("\n\n");
        instructions.push_str(GRAPHIFY_SKILL);
    }
    instructions
}

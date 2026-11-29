## Prerequisites for the next execution session
1. Run `T0`: Confirm `ready` from local `pi auth check --model openai/gpt-6.2-sol` and update `docs/spec/REQUIREMENTS.md` §1.
2. Run each implementation task (`T1`–`T5`) in a new local `pi` session (`hc run --bg --name <slug> --cwd /Users/dotdot/Workspace/dotdotgod-agents -- pi --provider openai --model gpt-6.2-sol --thinking high`), passing `/Users/dotdot/.agents/skills/ddg-planning/roles/implementer.md` and the relevant task specification. After each task, Antigravity independently reviews `git diff` and the tests.

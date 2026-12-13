# Mutation score (terminal formatting)

Measured locally on 2026-12-13 UTC at [cbd5bb71abdc44c0387ba18ae1f4cc67c8228f37](https://github.com/yungSNAT/Alcuin/commit/cbd5bb71abdc44c0387ba18ae1f4cc67c8228f37) · [src/cli_format.rs](https://github.com/yungSNAT/Alcuin/blob/cbd5bb71abdc44c0387ba18ae1f4cc67c8228f37/src/cli_format.rs).

**77.9%** from 180 caught, 48 missed and 3 timed out. Excluded for compilation errors in the mutated source · 10.

Each of 6 shards passed the same 16 tests before mutation and in the baseline. The shards cover all 241 planned mutations exactly once. The percentage uses the combined counts.

| Shard | Caught | Missed | Timed out | Excluded |
| --- | --- | --- | --- | --- |
| 0/6 | 29 | 11 | 0 | 1 |
| 1/6 | 30 | 3 | 3 | 5 |
| 2/6 | 34 | 4 | 0 | 3 |
| 3/6 | 24 | 16 | 0 | 1 |
| 4/6 | 36 | 5 | 0 | 0 |
| 5/6 | 27 | 9 | 0 | 0 |

| Mutation | Outcome |
| --- | --- |
| `src/cli_format.rs:8:5: replace spec_options -> impl Iterator<Item =&str> with ::std::iter::empty()` | CaughtMutant |
| `src/cli_format.rs:8:5: replace spec_options -> impl Iterator<Item =&str> with ::std::iter::once("")` | CaughtMutant |
| `src/cli_format.rs:8:5: replace spec_options -> impl Iterator<Item =&str> with ::std::iter::once("xyzzy")` | CaughtMutant |
| `src/cli_format.rs:15:5: replace long_flag -> Option<&str> with None` | CaughtMutant |
| `src/cli_format.rs:15:5: replace long_flag -> Option<&str> with Some("")` | CaughtMutant |
| `src/cli_format.rs:15:5: replace long_flag -> Option<&str> with Some("xyzzy")` | CaughtMutant |
| `src/cli_format.rs:21:5: replace takes_value -> bool with true` | MissedMutant |
| `src/cli_format.rs:21:5: replace takes_value -> bool with false` | MissedMutant |
| `src/cli_format.rs:24:5: replace root_options -> Value with Default::default()` | CaughtMutant |
| `src/cli_format.rs:27:5: replace commands -> Value with Default::default()` | CaughtMutant |
| `src/cli_format.rs:32:5: replace command_path -> Vec<String> with vec![]` | CaughtMutant |
| `src/cli_format.rs:32:5: replace command_path -> Vec<String> with vec![String::new()]` | CaughtMutant |
| `src/cli_format.rs:32:5: replace command_path -> Vec<String> with vec!["xyzzy".into()]` | CaughtMutant |
| `src/cli_format.rs:38:17: replace && with \|\| in command_path` | MissedMutant |
| `src/cli_format.rs:37:17: replace && with \|\| in command_path` | MissedMutant |
| `src/cli_format.rs:37:20: delete ! in command_path` | MissedMutant |
| `src/cli_format.rs:40:60: replace == with != in command_path` | MissedMutant |
| `src/cli_format.rs:50:16: replace == with != in command_path` | CaughtMutant |
| `src/cli_format.rs:54:58: replace && with \|\| in command_path` | MissedMutant |
| `src/cli_format.rs:54:39: replace && with \|\| in command_path` | MissedMutant |
| `src/cli_format.rs:54:20: delete ! in command_path` | MissedMutant |
| `src/cli_format.rs:58:16: delete ! in command_path` | CaughtMutant |
| `src/cli_format.rs:68:55: replace == with != in command_path` | CaughtMutant |
| `src/cli_format.rs:75:50: replace == with != in command_path` | CaughtMutant |
| `src/cli_format.rs:94:5: replace root_option_table -> Vec<RootOption> with vec![]` | CaughtMutant |
| `src/cli_format.rs:94:5: replace root_option_table -> Vec<RootOption> with vec![Default::default()]` | Unviable |
| `src/cli_format.rs:106:32: delete ! in root_option_table` | CaughtMutant |
| `src/cli_format.rs:112:50: replace && with \|\| in root_option_table` | MissedMutant |
| `src/cli_format.rs:112:45: replace == with != in root_option_table` | CaughtMutant |
| `src/cli_format.rs:128:5: replace negative_number -> bool with true` | CaughtMutant |
| `src/cli_format.rs:128:5: replace negative_number -> bool with false` | CaughtMutant |
| `src/cli_format.rs:135:48: replace && with \|\| in negative_number` | CaughtMutant |
| `src/cli_format.rs:135:31: delete ! in negative_number` | CaughtMutant |
| `src/cli_format.rs:137:9: replace \|\| with && in negative_number` | CaughtMutant |
| `src/cli_format.rs:138:55: replace && with \|\| in negative_number` | MissedMutant |
| `src/cli_format.rs:141:9: replace && with \|\| in negative_number` | CaughtMutant |
| `src/cli_format.rs:151:5: replace hoist_root_options -> Result<Vec<OsString>, String> with Ok(vec![])` | CaughtMutant |
| `src/cli_format.rs:151:5: replace hoist_root_options -> Result<Vec<OsString>, String> with Ok(vec![Default::default()])` | CaughtMutant |
| `src/cli_format.rs:155:47: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:155:40: replace == with != in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:155:74: replace == with != in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:157:50: replace && with \|\| in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:157:46: replace > with == in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:157:46: replace > with < in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:157:46: replace > with >= in hoist_root_options` | MissedMutant |
| `src/cli_format.rs:176:21: replace match guard next < args.len() with true in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:176:21: replace match guard next < args.len() with false in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:176:26: replace < with == in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:176:26: replace < with > in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:176:26: replace < with <= in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:178:22: replace += with -= in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:178:22: replace += with *= in hoist_root_options` | Timeout |
| `src/cli_format.rs:184:16: replace == with != in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:185:24: replace && with \|\| in hoist_root_options` | MissedMutant |
| `src/cli_format.rs:191:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:191:37: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:191:17: delete ! in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:201:37: replace && with \|\| in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:201:25: replace == with != in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:201:86: replace == with != in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:204:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:213:25: replace >= with < in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:222:22: replace += with -= in hoist_root_options` | Timeout |
| `src/cli_format.rs:222:22: replace += with *= in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:223:27: replace - with + in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:223:27: replace - with / in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:226:17: replace && with \|\| in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:225:17: replace && with \|\| in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:225:25: replace < with == in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:225:25: replace < with > in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:225:25: replace < with <= in hoist_root_options` | MissedMutant |
| `src/cli_format.rs:226:49: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:226:21: delete ! in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:228:22: replace += with -= in hoist_root_options` | Timeout |
| `src/cli_format.rs:228:22: replace += with *= in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:229:27: replace - with + in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:229:27: replace - with / in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:239:29: replace match guard option.optional with true in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:239:29: replace match guard option.optional with false in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:250:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:249:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:248:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:248:22: replace != with == in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:249:16: delete ! in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:256:32: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:271:13: replace && with \|\| in hoist_root_options` | Unviable |
| `src/cli_format.rs:270:51: replace && with \|\| in hoist_root_options` | MissedMutant |
| `src/cli_format.rs:270:61: replace > with == in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:270:61: replace > with < in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:270:61: replace > with >= in hoist_root_options` | MissedMutant |
| `src/cli_format.rs:271:78: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:290:31: replace \|\| with && in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:290:34: delete ! in hoist_root_options` | CaughtMutant |
| `src/cli_format.rs:310:5: replace command_name -> &str with ""` | CaughtMutant |
| `src/cli_format.rs:310:5: replace command_name -> &str with "xyzzy"` | CaughtMutant |
| `src/cli_format.rs:316:5: replace command_spec -> Option<Value> with None` | CaughtMutant |
| `src/cli_format.rs:316:5: replace command_spec -> Option<Value> with Some(Default::default())` | CaughtMutant |
| `src/cli_format.rs:322:51: replace == with != in command_spec` | CaughtMutant |
| `src/cli_format.rs:331:5: replace candidates -> Vec<String> with vec![]` | CaughtMutant |
| `src/cli_format.rs:331:5: replace candidates -> Vec<String> with vec![String::new()]` | CaughtMutant |
| `src/cli_format.rs:331:5: replace candidates -> Vec<String> with vec!["xyzzy".into()]` | CaughtMutant |
| `src/cli_format.rs:339:55: replace != with == in candidates` | MissedMutant |
| `src/cli_format.rs:356:13: replace && with \|\| in candidates` | Unviable |
| `src/cli_format.rs:355:13: replace && with \|\| in candidates` | Unviable |
| `src/cli_format.rs:369:5: replace edit_distance -> usize with 0` | CaughtMutant |
| `src/cli_format.rs:369:5: replace edit_distance -> usize with 1` | CaughtMutant |
| `src/cli_format.rs:380:45: replace != with == in edit_distance` | CaughtMutant |
| `src/cli_format.rs:380:40: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:380:40: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:380:52: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:380:52: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:381:36: replace + with - in edit_distance` | CaughtMutant |
| `src/cli_format.rs:381:36: replace + with * in edit_distance` | MissedMutant |
| `src/cli_format.rs:381:28: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:381:28: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:382:34: replace + with - in edit_distance` | CaughtMutant |
| `src/cli_format.rs:382:34: replace + with * in edit_distance` | CaughtMutant |
| `src/cli_format.rs:382:29: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:382:29: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:38: replace + with - in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:38: replace + with * in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:26: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:26: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:33: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:383:33: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:55: replace && with \|\| in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:31: replace && with \|\| in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:22: replace && with \|\| in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:18: replace > with == in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:18: replace > with < in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:18: replace > with >= in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:27: replace > with == in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:27: replace > with < in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:27: replace > with >= in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:43: replace == with != in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:38: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:38: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:50: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:50: replace - with / in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:67: replace == with != in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:62: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:62: replace - with / in edit_distance` | MissedMutant |
| `src/cli_format.rs:384:74: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:384:74: replace - with / in edit_distance` | CaughtMutant |
| `src/cli_format.rs:385:55: replace + with - in edit_distance` | MissedMutant |
| `src/cli_format.rs:385:55: replace + with * in edit_distance` | MissedMutant |
| `src/cli_format.rs:385:43: replace - with + in edit_distance` | CaughtMutant |
| `src/cli_format.rs:385:43: replace - with / in edit_distance` | MissedMutant |
| `src/cli_format.rs:385:50: replace - with + in edit_distance` | MissedMutant |
| `src/cli_format.rs:385:50: replace - with / in edit_distance` | MissedMutant |
| `src/cli_format.rs:392:5: replace suggest_similar -> String with String::new()` | CaughtMutant |
| `src/cli_format.rs:392:5: replace suggest_similar -> String with "xyzzy".into()` | CaughtMutant |
| `src/cli_format.rs:394:12: delete ! in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:408:38: replace <= with > in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:413:62: replace > with == in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:413:62: replace > with < in suggest_similar` | Unviable |
| `src/cli_format.rs:413:62: replace > with >= in suggest_similar` | MissedMutant |
| `src/cli_format.rs:413:46: replace / with % in suggest_similar` | MissedMutant |
| `src/cli_format.rs:413:46: replace / with * in suggest_similar` | MissedMutant |
| `src/cli_format.rs:413:27: replace - with + in suggest_similar` | MissedMutant |
| `src/cli_format.rs:413:27: replace - with / in suggest_similar` | MissedMutant |
| `src/cli_format.rs:414:25: replace < with == in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:414:25: replace < with > in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:414:25: replace < with <= in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:417:32: replace == with != in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:434:9: delete match arm 0 in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:435:9: delete match arm 1 in suggest_similar` | CaughtMutant |
| `src/cli_format.rs:440:5: replace option_flags -> Option<String> with None` | CaughtMutant |
| `src/cli_format.rs:440:5: replace option_flags -> Option<String> with Some(String::new())` | CaughtMutant |
| `src/cli_format.rs:440:5: replace option_flags -> Option<String> with Some("xyzzy".into())` | CaughtMutant |
| `src/cli_format.rs:452:40: replace == with != in option_flags` | CaughtMutant |
| `src/cli_format.rs:455:5: replace expected_arguments -> usize with 0` | CaughtMutant |
| `src/cli_format.rs:455:5: replace expected_arguments -> usize with 1` | MissedMutant |
| `src/cli_format.rs:467:5: replace commander_error -> Option<String> with None` | CaughtMutant |
| `src/cli_format.rs:467:5: replace commander_error -> Option<String> with Some(String::new())` | CaughtMutant |
| `src/cli_format.rs:467:5: replace commander_error -> Option<String> with Some("xyzzy".into())` | CaughtMutant |
| `src/cli_format.rs:470:9: delete match arm Some(ContextValue::String(value)) in commander_error` | CaughtMutant |
| `src/cli_format.rs:471:9: delete match arm Some(ContextValue::Strings(values)) in commander_error` | CaughtMutant |
| `src/cli_format.rs:475:9: delete match arm ErrorKind::UnknownArgument in commander_error` | MissedMutant |
| `src/cli_format.rs:504:9: delete match arm ErrorKind::InvalidValue in commander_error` | CaughtMutant |
| `src/cli_format.rs:517:9: delete match arm ErrorKind::MissingRequiredArgument in commander_error` | CaughtMutant |
| `src/cli_format.rs:490:35: delete ! in commander_error` | MissedMutant |
| `src/cli_format.rs:493:35: replace + with - in commander_error` | MissedMutant |
| `src/cli_format.rs:493:35: replace + with * in commander_error` | MissedMutant |
| `src/cli_format.rs:509:17: delete match arm Some(ContextValue::String(value)) in commander_error` | CaughtMutant |
| `src/cli_format.rs:512:16: delete ! in commander_error` | CaughtMutant |
| `src/cli_format.rs:533:5: replace compact_number -> String with String::new()` | CaughtMutant |
| `src/cli_format.rs:533:5: replace compact_number -> String with "xyzzy".into()` | CaughtMutant |
| `src/cli_format.rs:533:8: delete ! in compact_number` | CaughtMutant |
| `src/cli_format.rs:538:12: replace >= with < in compact_number` | CaughtMutant |
| `src/cli_format.rs:543:19: replace >= with < in compact_number` | CaughtMutant |
| `src/cli_format.rs:554:5: replace locale_number -> String with String::new()` | CaughtMutant |
| `src/cli_format.rs:554:5: replace locale_number -> String with "xyzzy".into()` | CaughtMutant |
| `src/cli_format.rs:554:26: replace < with == in locale_number` | CaughtMutant |
| `src/cli_format.rs:554:26: replace < with > in locale_number` | CaughtMutant |
| `src/cli_format.rs:554:26: replace < with <= in locale_number` | CaughtMutant |
| `src/cli_format.rs:555:50: replace / with % in locale_number` | CaughtMutant |
| `src/cli_format.rs:555:50: replace / with * in locale_number` | CaughtMutant |
| `src/cli_format.rs:555:32: replace * with + in locale_number` | CaughtMutant |
| `src/cli_format.rs:555:32: replace * with / in locale_number` | CaughtMutant |
| `src/cli_format.rs:562:17: replace == with != in locale_number` | CaughtMutant |
| `src/cli_format.rs:577:5: replace terminal_text -> Cow<'_, str> with Cow::Borrowed("")` | CaughtMutant |
| `src/cli_format.rs:577:5: replace terminal_text -> Cow<'_, str> with Cow::Owned("".to_owned())` | CaughtMutant |
| `src/cli_format.rs:577:5: replace terminal_text -> Cow<'_, str> with Cow::Borrowed("xyzzy")` | CaughtMutant |
| `src/cli_format.rs:577:5: replace terminal_text -> Cow<'_, str> with Cow::Owned("xyzzy".to_owned())` | CaughtMutant |
| `src/cli_format.rs:577:56: replace && with \|\| in terminal_text` | CaughtMutant |
| `src/cli_format.rs:577:43: replace && with \|\| in terminal_text` | CaughtMutant |
| `src/cli_format.rs:577:48: replace != with == in terminal_text` | CaughtMutant |
| `src/cli_format.rs:577:61: replace != with == in terminal_text` | CaughtMutant |
| `src/cli_format.rs:578:18: replace \|\| with && in terminal_text` | CaughtMutant |
| `src/cli_format.rs:578:8: delete ! in terminal_text` | CaughtMutant |
| `src/cli_format.rs:578:21: delete ! in terminal_text` | CaughtMutant |
| `src/cli_format.rs:584:22: replace && with \|\| in terminal_text` | CaughtMutant |
| `src/cli_format.rs:584:25: delete ! in terminal_text` | CaughtMutant |
| `src/cli_format.rs:584:37: replace && with \|\| in terminal_text` | CaughtMutant |
| `src/cli_format.rs:584:29: replace == with != in terminal_text` | CaughtMutant |
| `src/cli_format.rs:584:53: replace == with != in terminal_text` | CaughtMutant |
| `src/cli_format.rs:596:5: replace terminal_chunk -> String with String::new()` | CaughtMutant |
| `src/cli_format.rs:596:5: replace terminal_chunk -> String with "xyzzy".into()` | CaughtMutant |
| `src/cli_format.rs:608:5: replace azure_note -> Option<&'static str> with None` | CaughtMutant |
| `src/cli_format.rs:608:5: replace azure_note -> Option<&'static str> with Some("")` | CaughtMutant |
| `src/cli_format.rs:608:5: replace azure_note -> Option<&'static str> with Some("xyzzy")` | CaughtMutant |
| `src/cli_format.rs:608:8: delete ! in azure_note` | CaughtMutant |
| `src/cli_format.rs:610:20: replace == with != in azure_note` | CaughtMutant |
| `src/cli_format.rs:625:5: replace route_plan -> anyhow::Result<Value> with Ok(Default::default())` | CaughtMutant |
| `src/cli_format.rs:639:50: replace == with != in route_plan` | MissedMutant |
| `src/cli_format.rs:646:51: replace && with \|\| in route_plan` | MissedMutant |
| `src/cli_format.rs:646:69: replace == with != in route_plan` | MissedMutant |
| `src/cli_format.rs:671:62: replace \|\| with && in route_plan` | MissedMutant |
| `src/cli_format.rs:671:41: replace && with \|\| in route_plan` | CaughtMutant |
| `src/cli_format.rs:671:49: replace != with == in route_plan` | MissedMutant |
| `src/cli_format.rs:671:70: replace == with != in route_plan` | CaughtMutant |
| `src/cli_format.rs:739:5: replace provider_plans -> String with String::new()` | MissedMutant |
| `src/cli_format.rs:739:5: replace provider_plans -> String with "xyzzy".into()` | MissedMutant |
| `src/cli_format.rs:758:42: replace \|\| with && in provider_plans` | MissedMutant |
| `src/cli_format.rs:758:34: replace == with != in provider_plans` | MissedMutant |
| `src/cli_format.rs:776:5: replace project_sources -> String with String::new()` | CaughtMutant |
| `src/cli_format.rs:776:5: replace project_sources -> String with "xyzzy".into()` | CaughtMutant |
| `src/cli_format.rs:779:25: replace == with != in project_sources` | CaughtMutant |
| `src/cli_format.rs:786:12: delete ! in project_sources` | CaughtMutant |
| `src/cli_format.rs:803:68: delete ! in project_sources` | CaughtMutant |

Rust mutation score v1 uses 100 × caught / (caught + missed + timed out), rounded down to one decimal place. No viable mutants gives N/A. Only the named production file is in scope. No extra exclusions.

## Reproduce the measurement

Use a disposable checkout of the measured commit on Linux x86-64 with Rust 1.99.1 and cargo-mutants 27.1.0. The run used default features and offline dependencies. The command temporarily changes the selected source file. The local run used a 30-second limit per mutation. The manual workflow allows 90 seconds. Both count a timeout as viable and uncaught.

~~~sh
export CARGO_PROFILE_TEST_DEBUG=0 CARGO_TERM_COLOR=never RUST_TEST_THREADS=1 CARGO_PROFILE_TEST_OPT_LEVEL=0 CARGO_INCREMENTAL=1
for i in 0 1 2 3 4 5; do
  cargo test --locked -p alcuin --lib cli_format:: || exit $?
  code=0
  cargo mutants --no-config --no-shuffle --package alcuin --file src/cli_format.rs --cargo-arg=--locked --cargo-arg=--lib --cargo-test-arg=cli_format:: --in-place --timeout 30 --sharding slice --shard "$i/6" --output "results-$i" || code=$?
  case $code in 0|2|3) ;; *) exit "$code" ;; esac
done
~~~

## Updates

This is the last verified result for the scope above. To refresh it, run the manual mutation workflow on the default branch, check the evidence and submit the report and badge together for review. A failed run leaves the last verified result in place.

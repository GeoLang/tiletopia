use std::collections::{HashMap, HashSet};

use jiff::civil::DateTime;
use serde::{Deserialize, Serialize};

use crate::bcf_xml::{XmlNode, parse_xml};

const MOST_TASKS: usize = 50_000;
// .mpp files are OLE compound files
const OLE_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleTask {
    pub id: String,
    pub code: String,
    pub name: String,
    pub outline: Vec<String>,
    pub planned_start: DateTime,
    pub planned_finish: DateTime,
    pub actual_start: Option<DateTime>,
    pub actual_finish: Option<DateTime>,
}

pub fn read_schedule(file: &[u8]) -> Result<Vec<ScheduleTask>, String> {
    if file.starts_with(&OLE_MAGIC) {
        return Err(
            "an .mpp file cannot be read. In Microsoft Project, save the schedule as XML"
                .to_string(),
        );
    }
    let tasks = if file.starts_with(b"ERMHDR") {
        primavera_tasks(file)?
    } else {
        project_xml_tasks(file)?
    };
    if tasks.is_empty() {
        return Err("the schedule has no tasks".to_string());
    }
    if tasks.len() > MOST_TASKS {
        return Err(format!(
            "the schedule has {} tasks, up to {MOST_TASKS} can be read",
            tasks.len()
        ));
    }
    if let Some(task) = tasks
        .iter()
        .find(|task| task.planned_finish < task.planned_start)
    {
        return Err(format!("task {:?} finishes before it starts", task.code));
    }
    let mut ids = HashSet::new();
    if let Some(task) = tasks.iter().find(|task| !ids.insert(&task.id)) {
        return Err(format!("two tasks have the id {:?}", task.id));
    }
    Ok(tasks)
}

fn date_of(text: &str) -> Result<DateTime, String> {
    DateTime::strptime("%Y-%m-%d %H:%M", text)
        .or_else(|_| text.parse())
        .map_err(|_| format!("{text:?} is not a date"))
}

type PrimaveraRow<'file> = HashMap<&'file str, &'file str>;

fn primavera_tables(text: &str) -> Result<HashMap<&str, Vec<PrimaveraRow<'_>>>, String> {
    if text.trim_end().lines().last() != Some("%E") {
        return Err("the file is cut off, it has no %E line at its end".to_string());
    }
    let mut tables: HashMap<&str, Vec<PrimaveraRow>> = HashMap::new();
    let (mut table, mut columns) = ("", Vec::new());
    for (position, line) in text.lines().enumerate() {
        let mut fields = line.split('\t');
        match fields.next() {
            Some("%T") => {
                table = fields.next().unwrap_or_default().trim();
                columns.clear();
            }
            Some("%F") => columns = fields.map(str::trim).collect(),
            Some("%R") => {
                let values: Vec<&str> = fields.collect();
                if values.len() > columns.len() {
                    return Err(format!(
                        "line {} has {} values for the {} columns of {table}",
                        position + 1,
                        values.len(),
                        columns.len()
                    ));
                }
                let row = columns.iter().copied().zip(values).collect();
                tables.entry(table).or_default().push(row);
            }
            _ => {}
        }
    }
    Ok(tables)
}

fn primavera_tasks(file: &[u8]) -> Result<Vec<ScheduleTask>, String> {
    // primavera writes XER files in the code page of the Windows it runs on
    let text = match std::str::from_utf8(file) {
        Ok(text) => text.into(),
        Err(_) => encoding_rs::WINDOWS_1252.decode(file).0,
    };
    let tables = primavera_tables(&text)?;
    let rows = |table: &str| tables.get(table).map(Vec::as_slice).unwrap_or_default();
    if rows("PROJECT").len() > 1 {
        return Err(format!(
            "the file has {} projects, export one of them",
            rows("PROJECT").len()
        ));
    }
    let summaries: HashMap<&str, &PrimaveraRow> = rows("PROJWBS")
        .iter()
        .filter_map(|row| Some((*row.get("wbs_id")?, row)))
        .collect();
    let outline_of = |task: &PrimaveraRow| -> Result<Vec<String>, String> {
        let mut outline = Vec::new();
        let mut next = task.get("wbs_id");
        while let Some(summary) = next.and_then(|id| summaries.get(id)) {
            if outline.len() == summaries.len() {
                return Err("the work breakdown structure contains itself".to_string());
            }
            outline.push(summary.get("wbs_name").unwrap_or(&"").to_string());
            next = summary.get("parent_wbs_id");
        }
        outline.reverse();
        Ok(outline)
    };

    rows("TASK")
        .iter()
        // TT_WBS activities span the activities below them
        .filter(|row| row.get("task_type") != Some(&"TT_WBS"))
        .map(|row| -> Result<ScheduleTask, String> {
            let value = |column: &str| row.get(column).copied().filter(|value| !value.is_empty());
            let code = value("task_code").ok_or("an activity has no task_code")?;
            let required = |column: &str| {
                value(column).ok_or_else(|| format!("activity {code:?} has no {column}"))
            };
            let date =
                |text: &str| date_of(text).map_err(|reason| format!("activity {code:?}: {reason}"));
            Ok(ScheduleTask {
                id: code.to_string(),
                code: code.to_string(),
                name: value("task_name").unwrap_or(code).to_string(),
                outline: outline_of(row)?,
                planned_start: date(required("target_start_date")?)?,
                planned_finish: date(required("target_end_date")?)?,
                actual_start: value("act_start_date").map(date).transpose()?,
                actual_finish: value("act_end_date").map(date).transpose()?,
            })
        })
        .collect()
}

fn project_xml_tasks(file: &[u8]) -> Result<Vec<ScheduleTask>, String> {
    let root = parse_xml(file).map_err(|reason| {
        format!("the file is neither a Primavera XER nor a Microsoft Project XML: {reason}")
    })?;
    if root.name != "Project" {
        return Err(format!(
            "the XML starts with <{}>, a Microsoft Project XML starts with <Project>",
            root.name
        ));
    }
    let mut outline: Vec<String> = Vec::new();
    let mut tasks = Vec::new();
    for task in root
        .child("Tasks")
        .into_iter()
        .flat_map(|list| &list.children)
    {
        let is_set = |name: &str| task.child_text(name).as_deref() == Some("1");
        // a blank row of the task table is written with IsNull
        if is_set("IsNull") || task.child_text("Active").as_deref() == Some("0") {
            continue;
        }
        let id = task.required_child_text("UID")?;
        let name = task.child_text("Name").unwrap_or_default();
        let level: usize = task
            .required_child_text("OutlineLevel")?
            .parse()
            .map_err(|_| format!("task {name:?} has no numeric OutlineLevel"))?;
        // the row of the project itself has level 0
        if level == 0 {
            continue;
        }
        outline.truncate(level - 1);
        if is_set("Summary") {
            outline.push(name);
            continue;
        }
        let date = |node: &XmlNode, tag: &str| {
            node.child_text(tag)
                .map(|text| date_of(&text).map_err(|reason| format!("task {name:?}: {reason}")))
                .transpose()
        };
        let baseline = task
            .children
            .iter()
            .filter(|child| child.name == "Baseline")
            .find(|child| child.child_text("Number").as_deref() == Some("0"));
        // project moves Start and Finish to the actual dates, and the first plan stays in the baseline
        let planned = |tag: &str| -> Result<DateTime, String> {
            if let Some(planned) = baseline.map(|node| date(node, tag)).transpose()?.flatten() {
                return Ok(planned);
            }
            date(task, tag)?.ok_or_else(|| format!("task {name:?} has no {tag}"))
        };
        tasks.push(ScheduleTask {
            code: task.required_child_text("WBS")?,
            outline: outline.clone(),
            planned_start: planned("Start")?,
            planned_finish: planned("Finish")?,
            actual_start: date(task, "ActualStart")?,
            actual_finish: date(task, "ActualFinish")?,
            id,
            name: name.clone(),
        });
    }
    Ok(tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::civil::date;

    fn primavera(tables: &str) -> Vec<u8> {
        format!(
            "ERMHDR\t20.12\t2026-12-26\r\n{}\r\n%E\r\n",
            tables.replace('\n', "\r\n")
        )
        .into_bytes()
    }

    const TASK_COLUMNS: &str = "%T\tTASK\n%F\ttask_id\twbs_id\ttask_code\ttask_name\ttask_type\ttarget_start_date\ttarget_end_date\tact_start_date\tact_end_date\n";

    #[test]
    fn a_primavera_file_has_codes_dates_and_the_outline() {
        let file = primavera(&format!(
            "%T\tPROJWBS\n%F\twbs_id\tparent_wbs_id\twbs_name\n%R\t1\t\tHouse\n%R\t2\t1\tLevel 1\n\
             {TASK_COLUMNS}\
             %R\t7\t2\tA1010\tWalls\tTT_Task\t2027-03-01 08:00\t2027-03-12 17:00\t2027-03-03 08:00\t\n\
             %R\t8\t1\tA1000\tLevel 1\tTT_WBS\t2027-03-01 08:00\t2027-03-12 17:00\t\t"
        ));
        let expected = ScheduleTask {
            id: "A1010".to_string(),
            code: "A1010".to_string(),
            name: "Walls".to_string(),
            outline: vec!["House".to_string(), "Level 1".to_string()],
            planned_start: date(2027, 3, 1).at(8, 0, 0, 0),
            planned_finish: date(2027, 3, 12).at(17, 0, 0, 0),
            actual_start: Some(date(2027, 3, 3).at(8, 0, 0, 0)),
            actual_finish: None,
        };
        assert_eq!(read_schedule(&file).unwrap(), [expected]);
    }

    #[test]
    fn a_primavera_file_with_an_end_marker_after_every_table_is_read_whole() {
        let file = primavera(&format!(
            "%T\tPROJECT\n%F\tproj_id\n%R\t1\n%E\n{TASK_COLUMNS}\
             %R\t7\t\tA1\tWalls\tTT_Task\t2027-03-01 08:00\t2027-03-02 17:00\t\t"
        ));
        assert_eq!(read_schedule(&file).unwrap().len(), 1);
    }

    #[test]
    fn a_primavera_file_in_the_windows_code_page_keeps_its_letters() {
        let task =
            "%R\t7\t\tA1\tDecke gie\u{df}en\tTT_Task\t2027-03-01 08:00\t2027-03-02 17:00\t\t";
        let file: Vec<u8> = String::from_utf8(primavera(&format!("{TASK_COLUMNS}{task}")))
            .unwrap()
            .chars()
            .map(|character| u8::try_from(character).unwrap())
            .collect();
        assert_eq!(read_schedule(&file).unwrap()[0].name, "Decke gießen");
    }

    const PROJECT_XML: &str = r#"<?xml version="1.0"?><Project xmlns="http://schemas.microsoft.com/project"><Tasks>
        <Task><UID>0</UID><Name>House</Name><OutlineLevel>0</OutlineLevel><WBS>0</WBS><Summary>1</Summary></Task>
        <Task><UID>1</UID><Name>Level 1</Name><OutlineLevel>1</OutlineLevel><WBS>1</WBS><Summary>1</Summary></Task>
        <Task><UID>2</UID><Name>Walls &amp; doors</Name><OutlineLevel>2</OutlineLevel><WBS>1.1</WBS><Summary>0</Summary>
          <Start>2027-03-03T08:00:00</Start><Finish>2027-03-15T17:00:00</Finish><ActualStart>2027-03-03T08:00:00</ActualStart>
          <Baseline><Number>0</Number><Start>2027-03-01T08:00:00</Start><Finish>2027-03-12T17:00:00</Finish></Baseline></Task>
        <Task><UID>3</UID><IsNull>1</IsNull></Task>
        <Task><UID>4</UID><Name>Roof</Name><OutlineLevel>1</OutlineLevel><WBS>2</WBS><Summary>0</Summary>
          <Start>2027-04-01T08:00:00</Start><Finish>2027-04-02T17:00:00</Finish></Task>
        </Tasks></Project>"#;

    #[test]
    fn a_project_xml_takes_the_plan_from_the_baseline_and_leaves_out_summaries_and_blank_rows() {
        let tasks = read_schedule(PROJECT_XML.as_bytes()).unwrap();
        let [walls, roof] = tasks.as_slice() else {
            panic!("{tasks:?}")
        };
        assert_eq!(walls.name, "Walls & doors");
        assert_eq!(walls.code, "1.1");
        assert_eq!(walls.outline, ["Level 1"]);
        assert_eq!(walls.planned_start, date(2027, 3, 1).at(8, 0, 0, 0));
        assert_eq!(walls.planned_finish, date(2027, 3, 12).at(17, 0, 0, 0));
        assert_eq!(walls.actual_start, Some(date(2027, 3, 3).at(8, 0, 0, 0)));
        assert!(roof.outline.is_empty());
        assert_eq!(roof.planned_start, date(2027, 4, 1).at(8, 0, 0, 0));
    }

    #[test]
    fn a_file_that_is_no_whole_schedule_is_refused_with_the_reason() {
        let whole = primavera(&format!(
            "{TASK_COLUMNS}%R\t7\t\tA1\tWalls\tTT_Task\t2027-03-01 08:00\t2027-03-02 17:00\t\t"
        ));
        let no_date = primavera(&format!("{TASK_COLUMNS}%R\t7\t\tA1\tWalls\tTT_Task"));
        let two_projects = primavera(&format!(
            "%T\tPROJECT\n%F\tproj_id\n%R\t1\n%R\t2\n{TASK_COLUMNS}"
        ));
        let task = "%R\t7\t\tA1\tWalls\tTT_Task\t2027-03-01 08:00\t2027-03-02 17:00\t\t";
        let same_code = primavera(&format!("{TASK_COLUMNS}{task}\n{task}"));
        for (file, reason) in [
            (same_code, "two tasks have the id \"A1\""),
            (OLE_MAGIC.to_vec(), "save the schedule as XML"),
            (whole[..whole.len() - 4].to_vec(), "cut off"),
            (no_date, "activity \"A1\" has no target_start_date"),
            (two_projects, "2 projects"),
            (
                b"<APIBusinessObjects/>".to_vec(),
                "starts with <APIBusinessObjects>",
            ),
            (b"name;start".to_vec(), "neither a Primavera XER"),
            (primavera(TASK_COLUMNS), "has no tasks"),
        ] {
            let message = read_schedule(&file).unwrap_err();
            assert!(message.contains(reason), "{message}");
        }
    }
}

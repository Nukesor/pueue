use chrono::Local;
use pueue_lib::{GroupStatus, Settings, TaskResult, TaskStatus, log::clean_log_handles};

use crate::{
    daemon::{callbacks::spawn_callback, internal_state::state::LockedState},
    internal_prelude::*,
    ok_or_shutdown,
};

/// Check whether there are any finished processes
/// In case there are, handle them and update the shared state
pub fn handle_finished_tasks(settings: &Settings, state: &mut LockedState) {
    // Clone the state ref, so we don't have two mutable borrows later on.
    let finished = get_finished(state);

    // Nothing to do. Early return
    if finished.is_empty() {
        return;
    }

    for ((task_id, group, worker_id), finished_child) in finished {
        let (enqueued_at, start) = {
            let task = state.tasks().get(&task_id).unwrap();
            // Get the enqueued_at/start times from the current state.
            match task.status {
                TaskStatus::Running { enqueued_at, start }
                | TaskStatus::Paused { enqueued_at, start } => (enqueued_at, start),
                _ => {
                    error!("Discovered a finished task in unexpected state! Please report this.");
                    error!("Task {task_id}: {task:#?}");
                    (Local::now(), Local::now())
                }
            }
        };

        // Handle std::io errors on child processes.
        // I have never seen something like this, but it might happen.
        if let FinishedChild::Errored(error) = finished_child {
            let (_taks_id, _child) = state
                .children
                .0
                .get_mut(&group)
                .expect("Worker group must exist when handling finished tasks.")
                .remove(&worker_id)
                .expect("Errored child went missing while handling finished task.");

            // Update the tasks's state and return a clone for callback handling.
            let task = {
                let task = state.tasks_mut().get_mut(&task_id).unwrap();

                task.status = TaskStatus::Done {
                    enqueued_at,
                    start,
                    end: Local::now(),
                    result: TaskResult::Errored,
                };

                task.clone()
            };

            spawn_callback(settings, state, &task);
            error!("Child {} failed with io::Error: {:?}", task_id, error);

            state.pause_on_failure(settings, &task.group);
            continue;
        }

        let FinishedChild::Exited(exit_status) = finished_child else {
            unreachable!();
        };

        // Handle any tasks that exited with some kind of exit code
        //
        // Reuse the status already returned by try_wait() instead of calling
        // wait() again. On Windows, a JobObject completion notification is
        // consumed by try_wait(), so a second wait() can block forever (#690).
        let (_task_id, _child) = state
            .children
            .0
            .get_mut(&group)
            .expect("Worker group must exist when handling finished tasks.")
            .remove(&worker_id)
            .expect("Child went away while handling finished task.");

        // Processes with exit code 0 exited successfully
        // Processes with `None` have been killed by a Signal
        let result = task_result_from_status(exit_status);

        info!("Task {task_id} finished with result: {result:?}");

        // Update the tasks's state and return a clone for callback handling.
        let task = {
            let task = state
                .tasks_mut()
                .get_mut(&task_id)
                .expect("Task was removed before child process has finished!");

            task.status = TaskStatus::Done {
                enqueued_at,
                start,
                end: Local::now(),
                result: result.clone(),
            };

            task.clone()
        };
        spawn_callback(settings, state, &task);

        if let TaskResult::Failed(_) = result {
            state.pause_on_failure(settings, &task.group);
        }

        // Already remove the output files, if this group is being reset.
        if state
            .groups()
            .get(&task.group)
            .map(|group| group.status == GroupStatus::Reset)
            .unwrap_or(true)
        {
            clean_log_handles(task_id, &settings.shared.pueue_directory());
        }
    }

    ok_or_shutdown!(settings, state, state.save(settings));
}

enum FinishedChild {
    Exited(std::process::ExitStatus),
    Errored(std::io::Error),
}

/// Gather all finished tasks and sort them by finished and errored.
/// Returns the task ids together with the status returned by try_wait().
fn get_finished(state: &mut LockedState) -> Vec<((usize, String, usize), FinishedChild)> {
    let mut finished = Vec::new();
    for (group, children) in state.children.0.iter_mut() {
        for (worker_id, (task_id, child)) in children.iter_mut() {
            match child.try_wait() {
                // Handle a child error.
                Err(error) => {
                    finished.push((
                        (*task_id, group.clone(), *worker_id),
                        FinishedChild::Errored(error),
                    ));
                }
                // Child process did not exit yet
                Ok(None) => continue,
                Ok(Some(exit_status)) => {
                    finished.push((
                        (*task_id, group.clone(), *worker_id),
                        FinishedChild::Exited(exit_status),
                    ));
                }
            }
        }
    }

    finished
}

fn task_result_from_status(exit_status: std::process::ExitStatus) -> TaskResult {
    match exit_status.code() {
        Some(0) => TaskResult::Success,
        Some(exit_code) => TaskResult::Failed(exit_code),
        None => TaskResult::Killed,
    }
}

#[cfg(test)]
mod tests {
    use super::task_result_from_status;
    use pueue_lib::TaskResult;

    #[cfg(unix)]
    #[test]
    fn maps_unix_exit_status_to_task_result() {
        use std::os::unix::process::ExitStatusExt;

        assert_eq!(
            task_result_from_status(std::process::ExitStatus::from_raw(0)),
            TaskResult::Success
        );
        assert_eq!(
            task_result_from_status(std::process::ExitStatus::from_raw(3 << 8)),
            TaskResult::Failed(3)
        );
        assert_eq!(
            task_result_from_status(std::process::ExitStatus::from_raw(9)),
            TaskResult::Killed
        );
    }

    #[cfg(windows)]
    #[test]
    fn maps_windows_exit_status_to_task_result() {
        use std::os::windows::process::ExitStatusExt;

        assert_eq!(
            task_result_from_status(std::process::ExitStatus::from_raw(0)),
            TaskResult::Success
        );
        assert_eq!(
            task_result_from_status(std::process::ExitStatus::from_raw(3)),
            TaskResult::Failed(3)
        );
    }
}

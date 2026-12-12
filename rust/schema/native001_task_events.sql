-- Persist transitions in the same transaction as each task, including expiry and cancellation.
CREATE TRIGGER IF NOT EXISTS native_task_start AFTER INSERT ON a2a_tasks
BEGIN
  INSERT INTO a2a_task_events(task_id,event_type,created_at)
  VALUES (new.id,'submitted',COALESCE(new.created_at,datetime('now')));
  INSERT INTO a2a_task_events(task_id,event_type,created_at)
  SELECT new.id,new.state,COALESCE(new.updated_at,datetime('now')) WHERE new.state <> 'submitted';
END;
CREATE TRIGGER IF NOT EXISTS native_task_change AFTER UPDATE OF state ON a2a_tasks
WHEN new.state <> old.state
BEGIN
  INSERT INTO a2a_task_events(task_id,event_type,created_at)
  VALUES(new.id,new.state,COALESCE(new.updated_at,datetime('now')));
END;

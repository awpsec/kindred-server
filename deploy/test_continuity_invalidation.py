"""Run the shipped continuity migration against SQLite, without models or VMs."""
from pathlib import Path
import sqlite3
import unittest

MIGRATION=Path(__file__).resolve().parents[1]/'src/migrations/continuity-2.sql'


def fixture():
    c=sqlite3.connect(':memory:')
    c.executescript('''
      CREATE TABLE bots(id TEXT PRIMARY KEY,memory TEXT);
      CREATE TABLE chats(id TEXT PRIMARY KEY,members TEXT);
      CREATE TABLE runs(id TEXT PRIMARY KEY,bot_id TEXT,chat_id TEXT,round_id TEXT DEFAULT '',status TEXT DEFAULT 'completed',error TEXT DEFAULT '',output TEXT DEFAULT '');
      CREATE TABLE voice_calls(id TEXT PRIMARY KEY,chat_id TEXT,message_seq INTEGER,seconds INTEGER);
      CREATE TABLE chat_messages(seq INTEGER PRIMARY KEY,chat_id TEXT,sender TEXT,body TEXT,kind TEXT,run_id TEXT,suppressed INTEGER DEFAULT 0);
      CREATE TABLE events(seq INTEGER PRIMARY KEY,run_id TEXT,kind TEXT,body TEXT);
      CREATE TABLE run_message_sources(run_id TEXT PRIMARY KEY,message_seq INTEGER);
      CREATE TABLE message_send_modes(message_seq INTEGER PRIMARY KEY,mode TEXT);
      CREATE TABLE steering_requests(source_run_id TEXT PRIMARY KEY,run_id TEXT);
      CREATE TABLE followup_offers(id TEXT PRIMARY KEY,run_id TEXT,state TEXT);
      CREATE TABLE followup_offer_sources(source_run_id TEXT PRIMARY KEY,offer_id TEXT);
      CREATE TABLE checklists(id TEXT PRIMARY KEY,chat_id TEXT,body TEXT,revision INTEGER);
      INSERT INTO bots VALUES('bot','Keep existing rules');
      INSERT INTO chats VALUES('room','["bot"]');
      INSERT INTO runs(id,bot_id,chat_id,round_id,status) VALUES('run','bot','room','round','completed');
    ''')
    c.executescript(MIGRATION.read_text())
    return c


class ContinuityInvalidation(unittest.TestCase):
    def fixture(self):
        c=fixture()
        self.addCleanup(c.close)
        return c

    def test_hiding_activity_marker_does_not_invalidate_memory_or_history(self):
        self.check_visibility('task_progress')

    def test_checklist_revision_keeps_memory_and_history(self):
        c=self.fixture()
        c.execute("INSERT INTO checklists VALUES('list','room','Original checklist',1)")
        c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','list','checklist','run',0)")
        # Match plans.rs: mutate the canonical record, hide the prior reference,
        # then publish a fresh reference to the same record.
        c.execute("UPDATE checklists SET body='Corrected checklist',revision=revision+1 WHERE id='list'")
        c.execute("UPDATE chat_messages SET suppressed=1 WHERE chat_id='room' AND kind='checklist' AND body='list'")
        c.execute("INSERT INTO chat_messages VALUES(2,'room','bot','list','checklist','run',0)")
        self.assert_untouched(c)

    def assert_untouched(self,c):
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_memory_guard').fetchone(),(0,))
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_epochs').fetchone(),(0,))

    def test_app_bookkeeping_on_cards_is_not_a_source_edit(self):
        # Kind and new body, as the app writes them.
        for kind,operation in [
            ('workspace_artifact','suppressed=1'),('connector_artifact','suppressed=1'),('reminder_card','suppressed=1'),
            ('question',"kind='connection_card',body='{}'"),('visual_panel',"body='Updated panel'"),
            ('visual_panel',"body='This item was removed when its bot was permanently deleted.',kind='message'"),
        ]:
            for sender in ['bot','user']:
                with self.subTest(kind=kind,operation=operation,sender=sender):
                    c=self.fixture()
                    c.execute("INSERT INTO chat_messages VALUES(1,'room',?,'card',?,'run',0)",[sender,kind])
                    c.execute('UPDATE chat_messages SET '+operation+' WHERE seq=1')
                    self.assert_untouched(c)

    def test_hiding_bot_posts_and_promoting_a_final_reply_are_display_only(self):
        for kind in ['message','handoff','collaboration','notice']:
            with self.subTest(kind=kind):
                c=self.fixture();c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','Held during a call',?,'run',0)",[kind])
                c.execute('UPDATE chat_messages SET suppressed=1 WHERE seq=1');self.assert_untouched(c)
        c=self.fixture();c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','Done.\n\n','assistant','run',0)")
        c.execute("UPDATE chat_messages SET kind='result',body='Done.' WHERE seq=1");self.assert_untouched(c)
        c.execute("UPDATE chat_messages SET body='Something else' WHERE seq=1")
        self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone(),(1,))

    def test_people_in_shared_chats_are_protected_like_the_owner(self):
        c=self.fixture();c.execute("INSERT INTO chat_messages VALUES(1,'room','human:guest','Original rule','message','',0)")
        c.execute('UPDATE chat_messages SET suppressed=1 WHERE seq=1')
        self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone(),(1,))

    def check_visibility(self,kind):
        c=self.fixture()
        c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','persisted-record-id',?,'run',0)",[kind])
        c.execute('UPDATE chat_messages SET suppressed=1 WHERE seq=1')
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_memory_guard').fetchone()[0],0)
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_epochs').fetchone()[0],0)
        c.execute('UPDATE chat_messages SET suppressed=0 WHERE seq=1')
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_memory_guard').fetchone()[0],0)
        self.assertEqual(c.execute('SELECT memory FROM bots').fetchone()[0],'Keep existing rules')

    def test_user_edit_hide_and_delete_still_invalidate(self):
        for operation in ["UPDATE chat_messages SET body='Corrected rule' WHERE seq=1",'UPDATE chat_messages SET suppressed=1 WHERE seq=1','DELETE FROM chat_messages WHERE seq=1']:
            with self.subTest(operation=operation):
                c=self.fixture();c.execute("INSERT INTO chat_messages VALUES(1,'room','user','Original rule','message','run',0)")
                c.execute(operation)
                self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone()[0],1)
                self.assertEqual(c.execute('SELECT epoch FROM continuity_epochs').fetchone()[0],1)

    def test_presentation_body_changes_are_not_silently_exempted(self):
        c=self.fixture();c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','original','task_progress','run',0)")
        c.execute("UPDATE chat_messages SET body='changed' WHERE seq=1")
        self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone()[0],1)

    def test_execution_receipt_edit_and_delete_remain_protected(self):
        for operation in ["UPDATE events SET body='{}' WHERE seq=1",'DELETE FROM events WHERE seq=1']:
            with self.subTest(operation=operation):
                c=self.fixture();c.execute("INSERT INTO events VALUES(1,'run','tool_result','{\"text\":\"original result\"}')")
                c.execute(operation)
                self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone()[0],1)

    def test_upgrade_replaces_old_trigger_and_remains_idempotent(self):
        c=self.fixture()
        c.executescript('''DROP TRIGGER continuity_source_changed;
          CREATE TRIGGER continuity_source_changed AFTER UPDATE OF suppressed ON chat_messages BEGIN
            INSERT OR REPLACE INTO continuity_memory_guard VALUES('bot',1);
          END;''')
        c.executescript(MIGRATION.read_text());c.executescript(MIGRATION.read_text())
        c.execute("INSERT INTO chat_messages VALUES(1,'room','bot','record','task_progress','run',0)")
        c.execute('UPDATE chat_messages SET suppressed=1 WHERE seq=1')
        self.assertEqual(c.execute('SELECT count(*) FROM continuity_memory_guard').fetchone()[0],0)

    def test_unread_queued_message_can_be_edited_and_withdrawn(self):
        def queued(status):
            c=self.fixture();c.execute('UPDATE runs SET status=?',[status])
            c.execute("INSERT INTO chat_messages VALUES(1,'room','user','Unsent draft','message','',0)")
            c.execute("INSERT INTO run_message_sources VALUES('run',1)")
            c.execute("INSERT INTO message_send_modes VALUES(1,'queue')")
            return c
        c=queued('queued')
        c.execute("UPDATE chat_messages SET body='Edited unsent draft' WHERE seq=1");self.assert_untouched(c)
        c.execute("UPDATE chat_messages SET suppressed=1,kind='withdrawn' WHERE seq=1");self.assert_untouched(c)
        for status in ['running','completed','failed']:
            with self.subTest(status=status):
                c=queued(status);c.execute("UPDATE chat_messages SET body='Edited' WHERE seq=1")
                self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone(),(1,))

    def test_queued_edit_without_a_recorded_queue_mode_remains_conservative(self):
        c=self.fixture();c.execute("UPDATE runs SET status='queued'")
        c.execute("INSERT INTO chat_messages VALUES(1,'room','user','Unsent draft','message','',0)")
        c.execute("INSERT INTO run_message_sources VALUES('run',1)")
        c.execute("UPDATE chat_messages SET body='Edited unsent draft' WHERE seq=1")
        c.execute("UPDATE runs SET status='withdrawn'")
        c.execute("UPDATE chat_messages SET suppressed=1,kind='withdrawn' WHERE seq=1")
        self.assertEqual(c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone(),(1,))
        self.assertEqual(c.execute('SELECT epoch FROM continuity_epochs').fetchone(),(2,))

    def test_independent_reader_is_protected_when_recipient_has_not_started(self):
        c=self.fixture();c.execute("UPDATE runs SET status='queued'")
        c.execute("INSERT INTO chat_messages VALUES(1,'room','user','Original rule','message','',0)")
        c.execute("INSERT INTO run_message_sources VALUES('run',1)")
        c.execute("INSERT INTO bots VALUES('reader','Learned original rule')")
        c.execute("UPDATE chats SET members='[\"bot\",\"reader\"]' WHERE id='room'")
        c.execute("INSERT INTO chats VALUES('reader-dm','[\"reader\"]')")
        c.execute("INSERT INTO runs(id,bot_id,chat_id,round_id,status) VALUES('lookup','reader','reader-dm','lookup','completed')")
        c.execute("INSERT INTO continuity_sessions VALUES('lookup','reader','reader-dm',0,0,'fixture','fixture',1)")
        c.execute("INSERT INTO continuity_dependencies VALUES('lookup','room',0)")
        c.execute("INSERT INTO chat_messages VALUES(2,'reader-dm','reader','Learned original rule','assistant','lookup',0)")
        self.assertEqual(c.execute('SELECT body FROM continuity_current_messages WHERE seq=1').fetchone(),('Original rule',))
        self.assertIsNotNone(c.execute('SELECT seq FROM continuity_current_messages WHERE seq=2').fetchone())
        c.execute("UPDATE chat_messages SET body='Corrected rule' WHERE seq=1")
        self.assertEqual(c.execute("SELECT invalidated FROM continuity_memory_guard WHERE bot_id='reader'").fetchone(),(1,))
        self.assertIsNone(c.execute('SELECT seq FROM continuity_current_messages WHERE seq=2').fetchone())

    def test_started_handed_off_unknown_and_partially_delivered_messages_remain_protected(self):
        for scenario in ['running','old-start','context-built','transported','missing-run','other-recipient']:
            with self.subTest(scenario=scenario):
                c=self.fixture();c.execute("UPDATE runs SET status='queued'")
                c.execute("INSERT INTO chat_messages VALUES(1,'room','user','Original rule','message','',0)")
                c.execute("INSERT INTO run_message_sources VALUES('run',1)")
                if scenario=='running':c.execute("UPDATE runs SET status='running'")
                if scenario=='old-start':c.execute("INSERT INTO events VALUES(1,'run','run_started','{}')")
                if scenario=='context-built':c.execute("INSERT INTO continuity_sessions VALUES('run','bot','room',0,1,'fixture','fixture',1)")
                if scenario=='transported':
                    c.execute("INSERT INTO followup_offers VALUES('offer','parent','transported')")
                    c.execute("INSERT INTO followup_offer_sources VALUES('run','offer')")
                if scenario=='missing-run':c.execute('DELETE FROM runs')
                if scenario=='other-recipient':
                    c.execute("INSERT INTO runs(id,bot_id,chat_id,round_id,status) VALUES('other','another-bot','room','round','completed')")
                    c.execute("INSERT INTO run_message_sources VALUES('other',1)")
                c.execute("UPDATE chat_messages SET body='Corrected rule' WHERE seq=1")
                guard=c.execute('SELECT invalidated FROM continuity_memory_guard').fetchone()
                self.assertIsNotNone(guard,'Consumed or uncertain sources must remain protected')
                self.assertEqual(guard[0],1)


if __name__=='__main__':unittest.main()

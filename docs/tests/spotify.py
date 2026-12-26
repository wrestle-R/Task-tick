import importlib.util,json,stat,tempfile,unittest
from unittest.mock import patch
from pathlib import Path
spec=importlib.util.spec_from_file_location("spotify",Path(__file__).resolve().parents[2]/"desktop/hyprland/spotify.py")
spotify=importlib.util.module_from_spec(spec);spec.loader.exec_module(spotify)
class Recovery(unittest.TestCase):
 def test_stopped_engine_cannot_overwrite_saved_position(self):
  with tempfile.TemporaryDirectory() as folder:
   spotify.STATE=Path(folder)
   spotify.remember({"uri":"spotify:track:abc123","status":"playing","position_ms":42000})
   spotify.remember({"uri":"spotify:track:abc123","status":"stopped","position_ms":0})
   saved=spotify.STATE/"last-track.json"
   self.assertEqual(json.loads(saved.read_text())["position_ms"],42000)
   self.assertEqual(stat.S_IMODE(saved.stat().st_mode),0o600)
 def test_cold_recovery_restores_queue_offset_options_and_position(self):
  with tempfile.TemporaryDirectory() as folder,patch.object(spotify,'STATE',Path(folder)),patch.object(spotify,'RUNTIME',Path(folder)):
   sequence={'uris':['spotify:track:aaa','spotify:track:bbb'],'index':1}
   saved={'uri':'spotify:track:bbb','status':'playing','position_ms':42000,'duration_ms':180000,'volume':35,'shuffle':False,'repeat':'track','sequence':sequence}
   spotify.remember(saved);calls=[]
   def request(method,params=None,timeout=19):
    calls.append((method,params))
    if method=='state':return dict(saved,connected=True,logged_in=True,status='stopped' if len(calls)==1 else 'playing')
    return {}
   with patch.object(spotify,'request',request):result=spotify.toggle()
   self.assertIn(('play_sequence',sequence),calls)
   self.assertIn(('seek',{'position_ms':42000}),calls)
   self.assertLess(calls.index(('repeat_context',{'enabled':False})),calls.index(('repeat_track',{'enabled':True})))
   self.assertEqual(result['status'],'playing')
 def test_invalid_saved_queue_is_not_dispatched(self):
  with tempfile.TemporaryDirectory() as folder,patch.object(spotify,'STATE',Path(folder)),patch.object(spotify,'RUNTIME',Path(folder)):
   spotify.remember({'uri':'spotify:track:aaa','status':'paused','sequence':{'uris':['not-a-track'],'index':0}})
   with patch.object(spotify,'request',return_value={'connected':True,'logged_in':True,'status':'stopped'}) as request:
    with self.assertRaisesRegex(RuntimeError,'queue is invalid'):spotify.toggle()
    self.assertEqual(request.call_count,1)
class Watcher(unittest.TestCase):
    def test_missing_manager_preserves_direct_watch(self):
        with patch.object(spotify.sys, 'argv', ['spotify.py', 'watch']), \
             patch.object(spotify.subprocess, 'run', side_effect=FileNotFoundError()), \
             patch.object(spotify, 'watch') as watch:
            self.assertEqual(spotify.main(), 0)
            watch.assert_called_once_with()

    def test_existing_path_does_not_spawn_another_watcher(self):
        with patch.object(spotify.sys, 'argv', ['spotify.py', 'watch']), \
             patch.object(spotify.subprocess, 'run') as run, patch.object(spotify, 'watch') as watch:
            run.return_value.returncode = 0
            self.assertEqual(spotify.main(), 0)
            run.assert_called_once()
            watch.assert_not_called()

    def test_service_exits_when_socket_is_removed(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(spotify, 'RUNTIME', Path(folder)), \
             patch.object(spotify, 'SOCKET', Path(folder)/'missing.sock'), \
             patch.object(spotify, 'request', side_effect=[ConnectionRefusedError(), FileNotFoundError()]), \
             patch.object(spotify.time, 'sleep') as sleep:
            spotify.watch(active_only=True)
            sleep.assert_called_once_with(3)

    def test_paused_snapshot_skips_identical_writes_and_saves_updates(self):
        with tempfile.TemporaryDirectory() as folder, patch.object(spotify, 'STATE', Path(folder)):
            saved = {'status': 'paused', 'uri': 'spotify:track:abc123', 'position_ms': 20}
            spotify.remember(saved)
            with patch.object(spotify.os, 'replace') as replace:
                spotify.remember(saved)
                replace.assert_not_called()
            spotify.remember(dict(saved, position_ms=30))
            self.assertEqual(json.loads((Path(folder)/'last-track.json').read_text())['position_ms'], 30)


if __name__=="__main__":unittest.main()

# /// script
# requires-python = ">=3.11"
# dependencies = ["Pillow>=10"]
# ///
# Run via scripts/perf-rust.sh measure APP SERVER NEW_OUTPUT [BASELINE_JSON].
"""Native timing with X11 input, real HTTP readback and deterministic local data."""

from contextlib import contextmanager
from pathlib import Path
from PIL import ImageChops
import math
import platform
import sqlite3
import time
from fixture import MAIL_COUNT, seed_store, record_http
from perf_identity import ENV_KEYS, SEED, actual_fixture, native_mail_proof, native_task_proof
from perf_compare import EvidenceError, compare, measurement_build, method_identity, read_reference, succeeded

source = Path(__file__).resolve().parents[3]
helper = source/'scripts/ui-evidence.sh'
program = helper.read_text().split("<<'PY'\n",1)[1].rsplit('\nPY\n',1)[0]
exec(compile(program.rsplit('\ntry:\n',1)[0],str(helper),'exec'))


def bounds(window, box):
    _, left, top = window
    x1,y1,x2,y2 = box
    return left+x1,top+y1,left+x2,top+y2


def grab(display, window, box):
    return ImageGrab.grab(bbox=bounds(window,box),xdisplay=display.name).convert('RGB')


def change_pixels(before, after):
    return sum(count for i,count in enumerate(ImageChops.difference(before,after).convert('L').histogram()) if i>8)


def until(label, check, seconds=10, pause=.007):
    limit=time.monotonic()+seconds
    while time.monotonic()<limit:
        result=check()
        if result is not None:return result
        time.sleep(pause)
    raise RuntimeError('timeout waiting for '+label)


def observe_change(display, window, region, send, minimum=55, timeout=3):
    before=grab(display,window,region)
    start=time.monotonic_ns()
    send()
    def changed():
        now=grab(display,window,region)
        return time.monotonic_ns() if change_pixels(before,now)>=minimum else None
    end=until('visible changed pixels',changed,seconds=timeout)
    return (end-start)/1e6


def environment():
    cpu=next((line.split(':',1)[1].strip() for line in Path('/proc/cpuinfo').read_text().splitlines() if line.startswith('model name')),platform.processor())
    mem=Path('/proc/meminfo').read_text().splitlines()[0].split(':',1)[1].strip()
    return {'kernel':platform.release(),'arch':platform.machine(),'cpu':cpu,'visibleCpus':len(os.sched_getaffinity(0)),
            'memory':mem,'loadAverageStart':os.getloadavg(),'xvfbScreen':'1600x1000x24','viewport':[1440,900],
            'softwareRendering':True,'python':platform.python_version(),'sqlite':sqlite3.sqlite_version,
            'tesseract':command(['tesseract','--version']).splitlines()[0]}


class Fixture:
    """Owns real pinned process copies and one reproducible database template."""

    def __init__(self, work, supplied):
        self.work,self.binaries=work,{}
        self.display=Display()
        lib=xlib.CDLL('libX11.so.6')
        self.focus=binding(lib,'XSetInputFocus',xlib.c_int,xlib.c_void_p,xlib.c_ulong,xlib.c_int,xlib.c_ulong)
        self.sync=binding(lib,'XSync',xlib.c_int,xlib.c_void_p,xlib.c_int)
        self.token=secrets.token_hex(24)
        for name,spec in zip(('mc-app','mc-server'),supplied,strict=True):
            target=work/name
            shutil.copy2(spec,target)
            require(digest(spec)==digest(target),'binary changed while copying')
            self.binaries[name]=target
        self.env={'PATH':os.environ['PATH'],'LANG':'C.UTF-8','TZ':'UTC','DISPLAY':self.display.name,
                  'XAUTHORITY':os.environ['XAUTHORITY'],'WINIT_UNIX_BACKEND':'x11','LIBGL_ALWAYS_SOFTWARE':'1','WGPU_BACKEND':'gl',
                  'MC_BIND':'127.0.0.1:0','MAILCOLLECT_TOKEN':self.token}
        self.template=work/'template'
        self.template.mkdir(mode=0o700)
        with self.backend(self.template) as (_,address,env):
            api=lambda method,route,body=None:request('http://'+address,self.token,method,'/api'+route,body)
            api('PUT','/profile',{'displayName':'Synthetic performance','aliases':[],'emails':[],'timezone':'UTC'})
            api('PUT','/onboarding',{'skipped':True})
            self.account=api('POST','/accounts',{'provider':'imap','label':'Perf fixture','email':'perf@example.invalid','secret':'',
                      'config':{'host':'127.0.0.1','port':'1','tls':'false'}})['account']['id']
            api('PATCH','/accounts/'+self.account,{'enabled':False})
        seed_store(self.template/'store',self.account)

    @contextmanager
    def backend(self,cwd):
        runtime=cwd/'runtime';runtime.mkdir(mode=0o700,exist_ok=True)
        addr=cwd/'address'
        addr.unlink(missing_ok=True)
        env={**self.env,'HOME':str(cwd),'XDG_RUNTIME_DIR':str(runtime),'XDG_DATA_HOME':str(cwd/'xdg-data'),
             'XDG_CONFIG_HOME':str(cwd/'config'),'XDG_CACHE_HOME':str(cwd/'cache'),'XDG_STATE_HOME':str(cwd/'state'),
             'MC_DATA_DIR':str(cwd/'store'),'MC_ADDR_FILE':str(addr)}
        with process([str(self.binaries['mc-server'])],env,cwd,cwd/'server.log') as child:
            address=until('server bind',lambda:ready_file(addr,child),seconds=8)
            require(re.fullmatch(r'127\.0\.0\.1:[1-9]\d*',address),'server did not bind privately')
            yield child,address,env

    @contextmanager
    def instance(self, name):
        cwd=self.work/name;cwd.mkdir(mode=0o700)
        shutil.copytree(self.template/'store',cwd/'store')
        began=time.monotonic_ns()
        with self.backend(cwd) as (_,address,env), record_http(address) as (proxy,events):
            started=time.monotonic_ns()
            with process([str(self.binaries['mc-app'])],dict(env,MC_API_URL=proxy),cwd,cwd/'app.log') as app:
                window=until('real iced window',self.display.window,seconds=10)
                def api(method,route,body=None):return request('http://'+address,self.token,method,'/api'+route,body)
                yield (window,api,events,began,started)
                require(app.poll() is None,'application terminated during measurements')
                self.display.close(window)
                require(app.wait(timeout=25)==0,'application did not exit cleanly')

    def wheel(self,window,button):
        self.display.motion(self.display.connection,0,window[1]+944,window[2]+546,0)
        self.display.button(self.display.connection,button,1,0)
        self.display.button(self.display.connection,button,0,0)
        self.display.flush(self.display.connection)


def crop_text(display, window, region):
    path_suffix='png'
    image=grab(display,window,region)
    buffer=io.BytesIO();image.save(buffer,format=path_suffix.upper())
    read=subprocess.run(['tesseract','stdin','stdout','-l','eng','--psm','7'],input=buffer.getvalue(),capture_output=True,timeout=5,check=True)
    return re.sub(r'\s+','',read.stdout.decode()).upper()


def cold_mail(fixture, window, events, began, started):
    display=fixture.display
    until('first complete mail list reply',lambda:next((row for row in events if 'perf-mail-09999' in row.get('ids',[])),None),seconds=10)
    region=(565,341,710,362)
    def check():
        image=grab(display,window,region)
        darkness=sum(image.convert('L').histogram()[:150])
        return time.monotonic_ns() if darkness>56 else None
    visible=until('painted Inbox subject',check,seconds=12)
    text=crop_text(display,window,region)
    require('PERFMAIL09999' in text,f'cold target did not show first mail: {text}')
    return {'serverAndAppMs':(visible-began)/1e6,'appOnlyMs':(visible-started)/1e6,'visibleSubject':text}


def mail_samples(fixture,window,events,output,result):
    display=fixture.display
    def page_events():
        return [e for e in events if e['method']=='GET' and '/api/views/' in e['path']
                and 'cursor' in e and any(key and key.startswith('perf-mail-') for key in e['ids'][:1])]
    start=time.monotonic_ns()
    for _ in range(125):
        pages=page_events()
        if pages and pages[-1]['cursor'] is None:break
        prior=len(pages)
        deadline=time.monotonic()+12
        while len(page_events())==prior and time.monotonic()<deadline:
            display.click(window,527,866)
            time.sleep(.12)
        require(len(page_events())>prior, f'native next mail page missing after {prior} pages')
        time.sleep(.07)
    pages=page_events()
    ids={item for response in pages for item in response['ids']}
    result['pagination']={'rows':len(ids),'pages':len(pages),'elapsedMs':(time.monotonic_ns()-start)/1e6}
    require(len(ids)==MAIL_COUNT and pages[-1]['cursor'] is None,'native client did not finish all 10,000 fixture rows')
    display.grab(window).save(output/'list-loaded.png')
    scroll=[lambda i=i:fixture.wheel(window,5 if i%2==0 else 4) for i in range(22)]
    for name in ('scroll','select'):
        values=[]
        for index in range(22):
            if name=='scroll':
                ms=observe_change(display,window,(562,326,840,550),scroll[index],55,timeout=3)
            else:
                selected=index%2==0
                # The checked row moves down with the bulk toolbar. Observe its
                # actual box at each location, not unrelated chrome changes.
                def checked(y):
                    pixels=grab(display,window,(486,y-6,498,y+6))
                    colors=pixels.getcolors(144)
                    return sum(count for count,rgb in colors if rgb[0]<70 and rgb[2]>160)>48
                require(checked(380) != selected,'checkbox did not start in the expected state')
                started=time.monotonic_ns()
                display.click(window,492,347 if selected else 380)
                def check_box():
                    return time.monotonic_ns() if checked(380)==selected else None
                finished=until('real checkbox '+str(selected),check_box,seconds=3)
                ms=(finished-started)/1e6
            values.append(ms)
            time.sleep(.08)
        result[name]={'warmupsMs':values[:2],'samplesMs':values[2:],'p95Ms':sorted(values[2:])[math.ceil(.95*20)-1]}
    display.grab(window).save(output/'list-after-input.png')


def run(app,server,output,baseline=None):
    results={'environment':environment(),'seed':SEED,'method':method_identity(),'coverage':{},
             'coldStart':[],'list':{},'gantt':{},'failures':[]}
    if baseline is not None:
        binary_hashes = {'mc-app':digest(app),'mc-server':digest(server)}
        results['build'] = measurement_build(binary_hashes, baseline)
        results['baseline'] = {'reportSha256':baseline.raw_sha256,'build':baseline.build}
        mismatches = [key for key in ENV_KEYS if results['environment'][key] != baseline.report['environment'][key]]
        if mismatches:
            raise EvidenceError('candidate host or measurement environment differs: '+', '.join(mismatches))
    with tempfile.TemporaryDirectory(prefix='mailcollect-native-perf-') as tmp:
        fixture=Fixture(Path(tmp),(app,server))
        results['binariesSha256']={name:digest(path) for name,path in fixture.binaries.items()}
        results['fixtureSha256']=actual_fixture(fixture.template/'store/mailcollect.sqlite',fixture.account)
        if baseline is not None and results['binariesSha256']!=binary_hashes:
            raise EvidenceError('measured binary pair changed after its build receipt was verified')
        for index in range(5):
            try:
                with fixture.instance('cold-'+str(index)) as (window,api,events,start,app_start):
                    results['coldStart'].append(cold_mail(fixture,window,events,start,app_start))
                    print('cold',index,results['coldStart'][-1],flush=True)
                    if index==0: fixture.display.grab(window).save(output/'cold-usable.png')
            except (RuntimeError, OSError, subprocess.SubprocessError) as error: results['failures'].append({'cold':index,'error':str(error)})
        try:
            with fixture.instance('interactive') as (window,api,events,start,app_start):
                cold_mail(fixture,window,events,start,app_start)
                try:
                    mail_samples(fixture,window,events,output,results['list'])
                    results['coverage']['mail']=native_mail_proof(events)
                except (RuntimeError,OSError,subprocess.SubprocessError) as error:
                    fixture.display.grab(window).save(output/'list-failure.png')
                    results['failures'].append({'list':str(error)})
        except (RuntimeError,OSError,subprocess.SubprocessError) as error:
            results['failures'].append({'listProcess':str(error)})
        try:
            with fixture.instance('gantt') as (window,api,events,start,app_start):
                cold_mail(fixture,window,events,start,app_start)
                try:
                    gantt_samples(fixture,window,api,events,output,results['gantt'],
                                  (until,grab,observe_change,require,crop_text,change_pixels))
                    results['coverage']['tasks']=native_task_proof(events)
                except (RuntimeError,OSError,subprocess.SubprocessError) as error:
                    fixture.display.grab(window).save(output/'gantt-failure.png')
                    results['failures'].append({'gantt':str(error)})
        except (RuntimeError,OSError,subprocess.SubprocessError) as error:
            results['failures'].append({'ganttProcess':str(error)})
    results['environment']['loadAverageEnd']=os.getloadavg()
    try:
        results['benchmarks']=compare(results,baseline)
    except EvidenceError as error:
        results['benchmarks']={}
        results['comparisonError']=str(error)
    return results


from gantt import gantt_samples

if __name__=='__main__':
    app,server,out=[Path(arg).resolve() for arg in sys.argv[1:4]]
    out.mkdir(parents=True,exist_ok=False)
    try:
        baseline=read_reference(Path(sys.argv[4])) if len(sys.argv)>4 else None
        result=run(app,server,out,baseline)
    except (EvidenceError, OSError, RecursionError) as error:
        result={'comparisonError':str(error),'failures':[],'benchmarks':{}}
    (out/'report.json').write_text(json.dumps(result,indent=2,ensure_ascii=False)+'\n')
    if 'comparisonError' in result:
        print('not comparable: '+result['comparisonError'],file=sys.stderr)
        raise SystemExit(1)
    print(json.dumps(result['benchmarks']),flush=True)
    raise SystemExit(not succeeded(result,result['benchmarks']))

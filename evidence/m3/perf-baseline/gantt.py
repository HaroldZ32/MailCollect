# /// script
# requires-python = ">=3.11"
# dependencies = ["Pillow>=10"]
# ///
# Imported by measure.py, normally through scripts/perf-rust.sh.
"""Measure axis redraw and committed task drag from real native input."""

from datetime import datetime
import time


def gantt_samples(fixture,window,api,events,output,result,tools):
    until,grab,observe,require,crop_text,change_pixels=tools
    display=fixture.display
    rows=api('GET','/tasks')['items']
    require(len(rows)==1000 and all(row['status']=='confirmed' and row['time'].get('windowStart') for row in rows),'expected 1,000 plottable tasks over HTTP')
    initial={row['id']:row for row in rows}
    calls=len(events)
    display.click(window,76,232)
    until('native full task query',lambda:next((event for event in events[calls:] if event['path'].startswith('/api/tasks') and len(event.get('ids',[]))==1000),None),seconds=15)

    def bar():
        x0,y0=635,233
        screenshot=grab(display,window,(x0,y0,1407,323))
        for y in range(screenshot.height):
            xs=[x for x in range(screenshot.width) if screenshot.getpixel((x,y))==(47,124,246)]
            if len(xs)>=18:
                start,end=xs[0],xs[-1]
                if end-start<180:
                    return start+x0,end+x0,y+y0+5
        return None

    until('painted Gantt task strip',bar,seconds=12)
    require('1000' in crop_text(display,window,(289,168,422,186)).replace(',',''),'native Gantt did not show 1000 bars')
    result['taskRows']=len(rows)
    fixture.focus(display.connection,window[0],2,0)
    fixture.sync(display.connection,0)
    display.grab(window).save(output/'gantt-1000.png')
    axis=(635,193,1387,223)
    def zoom_click(x):
        _,left,top=window
        display.motion(display.connection,0,left+x,top+119,0)
        fixture.sync(display.connection,0)
        display.button(display.connection,1,1,0)
        fixture.sync(display.connection,0)
        display.button(display.connection,1,0,0)
        fixture.sync(display.connection,0)

    result['zoom']=[]
    for index in range(5):
        target=350 if index%2==0 else 386
        try:
            ms=observe(display,window,axis,lambda:zoom_click(target),120,timeout=4)
            result['zoom'].append({'mode':'day' if index%2==0 else 'week','ms':ms})
        except RuntimeError as error:
            result['zoom'].append({'error':str(error)})
        time.sleep(.22)
    display.click(window,386,119)
    time.sleep(.5)
    result['drag']=[]
    target_id=None
    for index in range(5):
        baseline=len(events)
        x1,x2,y=until('draggable bar',bar,seconds=5)
        point=min(x1+9,x2-8)
        dx=-28 if index%2==0 else 28
        _,left,top=window
        canvas=(635,230,1385,272)
        before_gesture=grab(display,window,canvas)
        display.motion(display.connection,0,point+left,y+top,0)
        display.flush(display.connection)
        time.sleep(.08)
        display.button(display.connection,1,1,0)
        display.flush(display.connection)
        time.sleep(.10)
        display.motion(display.connection,0,point+dx+left,y+top,0)
        display.flush(display.connection)
        time.sleep(.08)
        released=time.monotonic_ns()
        display.button(display.connection,1,0,0)
        display.flush(display.connection)
        try:
            write=until('real task PATCH acknowledgement',lambda:next((event for event in events[baseline:] if event['method']=='PATCH' and event['path'].startswith('/api/tasks/') and 'ackNs' in event),None),seconds=4)
            require(write['status']==200 and write.get('task'),'Gantt task PATCH did not commit')
            def painted():
                after=grab(display,window,canvas)
                return time.monotonic_ns() if change_pixels(before_gesture,after)>90 else None
            measured=until('post-commit native chart change',painted,seconds=4)
            task_id=write['task']['id']
            if target_id is not None: require(task_id==target_id,'drag switched task')
            target_id=task_id
            before=initial[task_id]['time']
            after=write['task']['time']
            delta=datetime.fromisoformat(after['windowStart'])-datetime.fromisoformat(before['windowStart'])
            require(delta.total_seconds()*dx>0,'Gantt drag failed to shift in requested direction')
            require(datetime.fromisoformat(after['windowEnd'])-datetime.fromisoformat(before['windowEnd'])==delta,'drag changed task duration')
            stored=next(row for row in api('GET','/tasks')['items'] if row['id']==task_id)
            require(stored==write['task'],'HTTP readback disagrees with commit')
            initial[task_id]=stored
            result['drag'].append({'taskId':task_id,'deltaSeconds':delta.total_seconds(),'ms':(measured-released)/1e6,
                                   'ackMs':(write['ackNs']-released)/1e6,'httpStatus':write['status']})
        except (RuntimeError,StopIteration) as error:
            result['drag'].append({'error':str(error),'from':[point,y],'to':[point+dx,y]})
        time.sleep(.25)
    display.grab(window).save(output/'gantt-after-actions.png')
    print('gantt',result,flush=True)

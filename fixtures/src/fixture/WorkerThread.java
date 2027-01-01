package fixture;

import fixturegen.Spec;

/**
 * Parked worker (scenario item 6). Each worker keeps fixture.Local objects in local variables
 * of known frames, then waits on {@code Roots.RELEASE}. Frames (outermost first):
 *
 * <pre>
 * worker 1: run -> outer1 [Local 11] -> inner1 [Local 12, Local 13, DomNode 402] -> park
 * worker 2: run -> outer2 [Local 21, Monitor 1 (locked), Local 22]              -> park
 * worker 3: run -> outer3 [Local 31, Local 32, Local 33]                         -> park
 * </pre>
 *
 * A subclass rather than a lambda so no hidden class with a fixture.* name appears.
 */
public final class WorkerThread extends Thread {
    public final int id;

    public WorkerThread(int id) {
        super(Spec.WORKER_NAME_PREFIX + id);
        this.id = id;
        setDaemon(true);
    }

    @Override
    public void run() {
        try {
            if (id == 1) {
                outer1();
            } else if (id == 2) {
                outer2();
            } else {
                outer3();
            }
        } catch (InterruptedException e) {
            Thread.currentThread().interrupt();
        }
    }

    private void outer1() throws InterruptedException {
        Local a = new Local(11);
        inner1();
        keep(a);
    }

    private void inner1() throws InterruptedException {
        Local b = new Local(12);
        Local c = new Local(13);
        DomNode cycleB = Builders.cycleEnteredFromTwoRoots();
        park();
        keep(b);
        keep(c);
        keep(cycleB);
    }

    private void outer2() throws InterruptedException {
        Local a = new Local(21);
        Monitor m = new Monitor(Spec.MONITOR_ID);
        synchronized (m) {
            Local b = new Local(22);
            park();
            keep(b);
        }
        keep(a);
    }

    private void outer3() throws InterruptedException {
        Local a = new Local(31);
        Local b = new Local(32);
        Local c = new Local(33);
        park();
        keep(a);
        keep(b);
        keep(c);
    }

    private static void park() throws InterruptedException {
        Roots.STARTED.countDown();
        Roots.RELEASE.await();
    }

    private static void keep(Object o) {
        if (o == null) {
            throw new AssertionError();
        }
    }
}

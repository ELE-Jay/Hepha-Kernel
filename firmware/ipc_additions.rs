
/// Create a semaphore handle for the board workload.
pub fn rt_sem_new(name: &str) -> Arc<Semaphore> {
    Arc::new(Semaphore {
        parent: unsafe { RTIntrFreeCell::new(_ipc_init(name, 1)) },
        count: Mutex::new(0),
    })
}

/// Wait forever. The upstream timed wait is not used by this board port.
pub fn rt_sem_wait(sem: Arc<Semaphore>) -> RtErrT {
    let level = rt_hw_interrupt_disable();
    {
        let mut count = sem.count.lock();
        if *count != 0 {
            *count -= 1;
            drop(count);
            rt_hw_interrupt_enable(level);
            return RT_EOK;
        }
    }
    let thread = rt_thread_self().unwrap();
    thread.inner.exclusive_access().error = RT_EOK;
    _ipc_list_suspend(sem.parent.exclusive_session(|ipc| ipc.clone()), thread.clone());
    rt_hw_interrupt_enable(level);
    let result = thread.inner.exclusive_access().error;
    result
}

package com.example.adapter.runtime;

import java.lang.reflect.Method;
import java.util.ServiceLoader;

public class Container {
    private final Handler handler = discovered().iterator().next();

    public void dispatch() {
        handler.handle();
    }

    public Handler reflective() throws Exception {
        Class<?> type = Class.forName("com.example.adapter.runtime.HandlerImplA");
        Object instance = type.getDeclaredConstructor().newInstance();
        Method method = type.getMethod("handle");
        method.invoke(instance);
        return (Handler) instance;
    }

    public Iterable<Handler> discovered() {
        return ServiceLoader.load(Handler.class);
    }
}

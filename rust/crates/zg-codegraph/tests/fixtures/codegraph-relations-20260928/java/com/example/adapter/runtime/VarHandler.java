package com.example.adapter.runtime;

public class VarHandler {
    public Object apply(Object request) {
        return request;
    }

    public Object varLoop(java.lang.reflect.InvocationHandler handler, Object proxy, Object[] args)
            throws Exception {
        return handler.invoke(proxy, null, args);
    }

    public Object varLookup(Class<?> type, Object target) throws Exception {
        var method = type.getMethod("handle");
        return method.invoke(target);
    }
}
